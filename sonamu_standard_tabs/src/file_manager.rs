//! A file tree next to the open documents.
//! Opened files are code editors embedded in the file manager's inner tree, so they can be plucked out of it.

use crate::{code_editor::CodeEditorApplet, pdf_preview::PdfPreviewApplet};
use sonamu_common::{
    command::{self, CommandResult, Signature, Value},
    sap::{
        client_handle::ClientHandle,
        detached::DetachedTree,
        packets::{
            AwaitedWl, NewWlSurface, NodeAction, OpenApplet, SpawnPosition, StandardEvent,
            StandardRequest, SwipeView, WlSurfaceId,
        },
        session::{SavedApplet, SavedTree},
    },
    settings::{self, Palette, Settings},
    utils::tree::{
        recursive_tree::RecursiveTreeNode,
        tree_node_path::TreeNodePath,
        world_tree::{Step, WorldTree, WorldTreePath},
    },
};
use sonamu_sttk::{
    command_hub::program_command,
    creatable_applet::CreatableNodularApplet,
    nodular_applet::{
        Answer, AppletContext, AppletSpawner, AppletSpawnerTrait, EmbeddedId, NodeRequest,
        NodularAppletInitializer, StandardApplet, swipe,
    },
    opener::{self, Opener},
    session,
    standard_keybinds::{handle_standard_keybinds, standard_keybind_request},
    ui::{
        self, INDENT, PAD, Rows, row_height,
        tree_list::{TreeAction, TreeArea, TreeList, TreeRow},
    },
    wl_surface_applet::WlSurfaceApplet,
};
use sonamu_ui::{
    color::Color,
    display_units::{DisplayContainerSize, ToPx},
    ui_element::{Style, UIElement, UITree},
    ui_event::{KeyModifiers, KeySymbol, MouseEvent, MouseEventKind, UIEvent},
};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
};

/// Of the width, for the file list
const LIST_SPLIT: f32 = 0.3;
/// Directory names: the focused border's color, so they differ from files (`fg`) and the open one (`accent`)
fn dir_text() -> Color {
    settings::get().border.focused
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pane {
    Files,
    Document,
}

/// An element of its inner tree, eg selected in its own treeview selector
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Element {
    /// The file manager itself (its inner root)
    Root,
    Document(usize),
}

/// What `command` takes
const COMMANDS: [Signature; 3] = [
    Signature {
        name: "root",
        params: "",
        returns: "string",
        effect: command::Effect::Read,
        doc: "its directory",
    },
    Signature {
        name: "selected",
        params: "",
        returns: "string?",
        effect: command::Effect::Read,
        doc: "the selected file or directory",
    },
    Signature {
        name: "open",
        params: "path: string",
        returns: "nil",
        effect: command::Effect::Modify,
        doc: "show a file's document (opening it)",
    },
];

/// A visible row of the file tree
struct Entry {
    path: PathBuf,
    depth: usize,
    is_dir: bool,
}

/// An embedded applet, shown next to the file list
struct Document {
    id: EmbeddedId,
    handle: ClientHandle,
    /// `None` if it was placed here rather than opened
    file: Option<PathBuf>,
    /// The wl surface it shows (eg Zathura's for a PDF)
    wl: Option<WlSurfaceId>,
}

/// A file shown in place of the active document until another is (`open` keeps its editor)
struct Preview {
    file: PathBuf,
    /// `None` if it can't be read
    document: Option<Document>,
}

fn is_pdf(file: &Path) -> bool {
    file.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

pub struct FileManagerApplet {
    root: PathBuf,
    expanded: HashSet<PathBuf>,
    /// Visible rows, rebuilt when `expanded` changes
    entries: Vec<Entry>,
    /// The entries' list: the selected one, scroll, hover
    list: TreeList<PathBuf>,
    /// Only the header (toggle button and title) shows, and the document takes the width under it.
    /// `None` until the toggle is clicked: collapsed while focus is on a document
    list_collapsed: Option<bool>,
    /// Whether the documents were last sized for a collapsed list
    sized_collapsed: bool,

    documents: Vec<Document>,
    active: Option<usize>,
    pane: Pane,
    /// `Some` while selecting an element of its inner tree (traversing), rather than taking input in `pane`
    selecting: Option<Element>,
    /// Shown instead of the header until the next key (eg a file that can't be opened)
    status: Option<String>,
    /// `root` is the directory of the tree it is in (eg a group's), rather than one it was given
    follows_directory: bool,
    palette: Palette,

    /// Of the file under the mouse, else of the one selected while the file list has the keys (`previewed`)
    preview: Option<Preview>,
    /// The file list row under the mouse
    hovered: Option<usize>,
    /// PDF viewer processes started for these PDFs (or restored wl clients), whose windows become documents
    /// (`take_wl_surface`)
    starting: Vec<(u32, Option<PathBuf>)>,
    /// Pids of `starting` processes that ended, from the threads waiting on them
    exited_sender: mpsc::Sender<u32>,
    exited: mpsc::Receiver<u32>,

    /// A swipe between two documents, drawn instead of the shown one (#141)
    swipe: Option<SwipeView>,

    size: DisplayContainerSize,
    hook: AppletContext,
}
impl CreatableNodularApplet<PathBuf> for FileManagerApplet {
    fn new(root: PathBuf, hook: AppletContext) -> Self {
        let (exited_sender, exited) = mpsc::channel();
        let mut file_manager = Self {
            root,
            expanded: HashSet::new(),
            entries: Vec::new(),
            list: TreeList::new(true),
            list_collapsed: None,
            sized_collapsed: false,
            documents: Vec::new(),
            active: None,
            pane: Pane::Files,
            selecting: None,
            status: None,
            follows_directory: false,
            palette: Palette::default(),
            swipe: None,
            preview: None,
            hovered: None,
            starting: Vec::new(),
            exited_sender,
            exited,
            // until the node sends a size
            size: DisplayContainerSize::new(800, 600),
            hook,
        };
        file_manager.rebuild_entries();
        file_manager
    }
}
impl FileManagerApplet {
    /// Args: the root directory (default: the directory of the tree it is in, eg a group's).
    /// Restored with its documents as its saved inner tree's children (`save`).
    #[must_use]
    pub fn get_applet_spawner() -> AppletSpawner {
        struct Spawner;
        impl AppletSpawnerTrait for Spawner {
            fn create_initializer(&self, args: &[&str]) -> Option<NodularAppletInitializer> {
                self.restore_initializer(args, SavedTree::default())
            }

            fn restore_initializer(
                &self,
                args: &[&str],
                inner: SavedTree,
            ) -> Option<NodularAppletInitializer> {
                let root = args.first().map(PathBuf::from);
                let follows_directory = root.is_none();
                // until its node answers
                let root = root.or_else(|| std::env::current_dir().ok())?;
                Some(NodularAppletInitializer::new(move |hook: AppletContext| {
                    if follows_directory {
                        hook.get_directory();
                    }
                    let mut file_manager = FileManagerApplet::new(root, hook);
                    file_manager.follows_directory = follows_directory;
                    file_manager.restore_documents(inner.children);
                    Box::new(file_manager)
                }))
            }

            fn commands(&self) -> &'static [Signature] {
                &COMMANDS
            }

            fn duplicate(&self) -> AppletSpawner {
                Box::new(Self)
            }
        }
        Box::new(Spawner)
    }

    fn title(&self) -> String {
        let name = self.root.file_name().map_or_else(
            || self.root.display().to_string(),
            |name| name.to_string_lossy().into(),
        );
        format!("{name}/")
    }

    fn rebuild_entries(&mut self) {
        self.entries.clear();
        push_entries(&self.root, 0, &self.expanded, &mut self.entries);
        let rows = self.rows();
        let selected = kept_selection(self.list.selected().map(PathBuf::as_path), &self.entries);
        self.list.set_selected(selected, &rows, &self.list_area());
    }

    /// The entries as the list's rows: directories with an arrow in their color, open files in the accent
    fn rows(&self) -> Vec<TreeRow<PathBuf>> {
        self.entries
            .iter()
            .map(|entry| {
                let name = entry
                    .path
                    .file_name()
                    .map_or_default(|name| name.to_string_lossy().into_owned());
                let is_open = || {
                    self.documents
                        .iter()
                        .any(|document| document.file.as_ref() == Some(&entry.path))
                };
                let (text, color, expander) = if entry.is_dir {
                    (name, dir_text(), Some(!self.expanded.contains(&entry.path)))
                } else if is_open() {
                    // under directories' names
                    (format!("  {name}"), self.palette.accent, None)
                } else {
                    (format!("  {name}"), self.palette.fg, None)
                };
                TreeRow {
                    color: Some(color),
                    expander,
                    ..TreeRow::new(entry.path.clone(), entry.depth, text)
                }
            })
            .collect()
    }

    /// The selected entry
    fn selected_entry(&self) -> Option<&Entry> {
        let selected = self.list.selected()?;
        self.entries.iter().find(|entry| entry.path == *selected)
    }

    fn list_width(&self) -> u32 {
        (self.size.width as f32 * LIST_SPLIT).to_px()
    }

    /// The element focus is on
    fn page(&self) -> Element {
        match (self.selecting, self.active) {
            (Some(selecting), _) => selecting,
            (None, Some(index)) if self.pane == Pane::Document => Element::Document(index),
            _ => Element::Root,
        }
    }

    /// The element at `path` in its inner tree
    fn page_at(&self, path: &WorldTreePath) -> Option<Element> {
        match *path.0.as_slice() {
            [] => Some(Element::Root),
            [Step::Child(index)] if index < self.documents.len() => Some(Element::Document(index)),
            _ => None,
        }
    }

    fn collapsed_on(&self, page: Element) -> bool {
        self.list_collapsed
            .unwrap_or(matches!(page, Element::Document(_)))
    }

    fn is_list_collapsed(&self) -> bool {
        self.collapsed_on(self.page())
    }

    /// Left of the document body: under the list's header when it is collapsed
    fn body_left(&self) -> u32 {
        if self.is_list_collapsed() {
            0
        } else {
            self.list_width()
        }
    }

    fn document_size(&self) -> DisplayContainerSize {
        DisplayContainerSize::new(
            self.size.width.saturating_sub(self.body_left()),
            self.size.height.saturating_sub(row_height().to_px()),
        )
    }

    /// The entries' list, under the header
    fn list_area(&self) -> TreeArea {
        TreeArea {
            left: 0.0,
            top: row_height(),
            width: self.list_width() as f32,
            height: self.size.height as f32 - row_height(),
        }
    }

    fn resize_documents(&self) {
        let document_size = self.document_size();
        let preview = self
            .preview
            .as_ref()
            .and_then(|preview| preview.document.as_ref());
        for document in self.documents.iter().chain(preview) {
            document
                .handle
                .send_event(StandardEvent::UIEvent(UIEvent::WindowResized(
                    document_size,
                )));
        }
    }

    /// Resizes the documents if the list collapsed or expanded since
    fn fit_documents(&mut self) {
        let collapsed = self.is_list_collapsed();
        if collapsed != self.sized_collapsed {
            self.sized_collapsed = collapsed;
            self.resize_documents();
        }
    }

    fn toggle_list(&mut self) {
        let collapsed = !self.is_list_collapsed();
        self.list_collapsed = Some(collapsed);
        if collapsed {
            self.set_pane(Pane::Document);
        }
        self.fit_documents();
    }

    /// What the list asked: a directory toggles, a file opens
    fn list_action(&mut self, action: TreeAction<PathBuf>) {
        match action {
            // not draggable
            TreeAction::Ignored | TreeAction::Moved | TreeAction::Drop { .. } => {}
            TreeAction::Open(path) if !path.is_dir() => self.open(path),
            TreeAction::Open(path) | TreeAction::Toggle(path) => {
                if !self.expanded.remove(&path) {
                    self.expanded.insert(path);
                }
                self.rebuild_entries();
            }
        }
    }

    /// The open document showing the file
    fn document_index(&self, file: &Path) -> Option<usize> {
        self.documents
            .iter()
            .position(|document| document.file.as_deref() == Some(file))
    }

    /// Shows the file's document, making one if it isn't open with what opens it (`opener`): for the code editor,
    /// its preview's editor or a new one; another applet embedded; a program's window once it arrives
    fn open(&mut self, file: PathBuf) {
        if let Some(index) = self.document_index(&file) {
            self.set_active(Some(index));
            self.set_pane(Pane::Document);
            return;
        }
        match opener::resolve(&file) {
            Some(Opener::Applet(open)) if open.applet == "code_editor" => self.open_in_editor(file),
            Some(Opener::Applet(OpenApplet { applet, args })) => {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let initializer = self
                    .hook
                    .find_applet_spawner(&applet)
                    .and_then(|spawner| spawner.create_initializer(&args));
                let Some(initializer) = initializer else {
                    self.status = Some(format!("Can't open with {applet}"));
                    return;
                };
                let (id, handle) = self.hook.embed(initializer);
                self.add_document(Document {
                    id,
                    handle,
                    file: Some(file),
                    wl: None,
                });
            }
            Some(Opener::Command(argv)) => self.start_program(&argv, file),
            None => self.status = Some(format!("Nothing opens {}", file.display())),
        }
    }

    fn open_in_editor(&mut self, file: PathBuf) {
        let document = match self.preview.take() {
            Some(Preview {
                file: previewed,
                document: Some(document),
            }) if previewed == file => document,
            preview => {
                self.preview = preview;
                // shown in the header rather than as an editor showing the error
                if let Err(err) = std::fs::read_to_string(&file) {
                    self.status = Some(format!("Can't open: {err}"));
                    return;
                }
                let (id, handle) = self
                    .hook
                    .embed(CodeEditorApplet::get_boxed_initiator(file.clone()));
                Document {
                    id,
                    handle,
                    file: Some(file),
                    wl: None,
                }
            }
        };
        self.add_document(document);
    }

    /// Its window becomes the file's document (`take_wl_surface`), unless it's starting already
    fn start_program(&mut self, argv: &[String], file: PathBuf) {
        if self
            .starting
            .iter()
            .any(|(_, starting)| starting.as_ref() == Some(&file))
        {
            return;
        }
        let Some((program, args)) = argv.split_first() else {
            return;
        };
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.start(program_command(program, &args), Some(file));
    }

    /// Its window becomes a document (`take_wl_surface`)
    fn start(&mut self, mut command: Command, file: Option<PathBuf>) {
        match command.spawn() {
            Ok(mut child) => {
                let pid = child.id();
                self.starting.push((pid, file));
                // published as `awaiting_wl`, so its window comes here wherever focus is
                self.hook.damage_treeview();
                let program = command.get_program().to_string_lossy();
                self.status = Some(format!("Starting {program}..."));
                let exited = self.exited_sender.clone();
                let waker = self.hook.waker();
                // reaps it
                std::thread::spawn(move || {
                    let _ = child.wait();
                    let _ = exited.send(pid);
                    waker.wake();
                });
            }
            Err(err) => {
                let program = command.get_program().to_string_lossy();
                self.status = Some(format!("Can't start {program}: {err}"));
            }
        }
    }

    /// Makes its saved documents again, none active; wl clients are started, their windows becoming documents
    fn restore_documents(&mut self, documents: Vec<SavedTree>) {
        for saved in documents.into_iter().filter_map(|document| document.main) {
            let file = saved_file(&saved);
            match saved {
                SavedApplet::Wl(wl) => {
                    if let Some(command) = session::restore_command(&wl) {
                        self.start(command, file);
                    }
                }
                saved => {
                    let (id, handle) = self.hook.embed(session::restore(saved));
                    self.add_document(Document {
                        id,
                        handle,
                        file,
                        wl: None,
                    });
                }
            }
        }
        self.set_active(None);
        self.set_pane(Pane::Files);
    }

    /// Closes the document; a wl client is asked first, and its document goes once its window does
    fn close_document(&mut self, index: usize) {
        if self.documents[index].wl.is_some() {
            self.documents[index]
                .handle
                .send_event(StandardEvent::CloseRequest {
                    with_children: false,
                });
        } else {
            self.remove_document(index);
        }
    }

    /// The file to show in place of the active document: under the mouse, else selected while the file list has
    /// the keys
    fn previewed(&self) -> Option<&Path> {
        let entry = match self.hovered {
            Some(index) => self.entries.get(index)?,
            None if self.pane == Pane::Files && self.selecting.is_none() => {
                self.selected_entry()?
            }
            None => return None,
        };
        (!entry.is_dir).then_some(entry.path.as_path())
    }

    /// Embeds an editor (or for a PDF, its first page) for the previewed file, unless it is open
    fn update_preview(&mut self) {
        let file = self
            .previewed()
            .filter(|file| self.document_index(file).is_none())
            .map(Path::to_path_buf);
        if self.preview.as_ref().map(|preview| &preview.file) == file.as_ref() {
            return;
        }
        self.preview = file.map(|file| {
            // the PDF preview shows its own errors
            let readable = is_pdf(&file) || opener::looks_like_text(&file);
            let document = readable.then(|| {
                let initializer = if is_pdf(&file) {
                    PdfPreviewApplet::get_boxed_initiator(file.clone())
                } else {
                    CodeEditorApplet::get_boxed_initiator(file.clone())
                };
                let (id, handle) = self.hook.embed(initializer);
                handle.send_event(StandardEvent::UIEvent(UIEvent::WindowResized(
                    self.document_size(),
                )));
                // it doesn't take keys
                handle.send_event(StandardEvent::FocusChanged(false));
                Document {
                    id,
                    handle,
                    file: Some(file.clone()),
                    wl: None,
                }
            });
            Preview { file, document }
        });
        self.hook.damage_window();
    }

    /// The swipe and the pages it is between (`page_at`)
    fn swiped_pages(&self) -> Option<(&SwipeView, Element, Option<Element>)> {
        let swipe = self.swipe.as_ref()?;
        let to = match &swipe.to {
            Some(to) => Some(self.page_at(to)?),
            None => None,
        };
        Some((swipe, self.page_at(&swipe.from)?, to))
    }

    /// The swipe and the documents it is between, if it is between documents (not eg the file manager itself)
    fn swiped_documents(&self) -> Option<(&SwipeView, &Document, Option<&Document>)> {
        let document = |page| match page {
            Element::Document(index) => Some(&self.documents[index]),
            Element::Root => None,
        };
        let (swipe, from, to) = self.swiped_pages()?;
        let to = match to {
            Some(to) => Some(document(to)?),
            None => None,
        };
        Some((swipe, document(from)?, to))
    }

    /// The whole file manager with focus on `page`
    fn render_page(&self, size: DisplayContainerSize, page: Element) -> UITree {
        let collapsed = self.collapsed_on(page);
        let list_width = self.list_width() as f32;
        let list_height = if collapsed {
            row_height()
        } else {
            size.height as f32
        };
        let body_left = if collapsed { 0.0 } else { list_width };
        let documents_width = size.width as f32 - body_left;
        UITree::new_styled(
            // the page brought in by a swipe covers the other
            UIElement::Backgrounded(ui::bg(&self.palette)),
            Style::absolute([0.0, 0.0], [size.width as f32, size.height as f32]),
            vec![
                UITree::new_styled(
                    UIElement::Nothing,
                    Style::absolute([0.0, 0.0], [list_width, list_height]),
                    vec![self.render_list(list_width, collapsed)],
                ),
                UITree::new_styled(
                    UIElement::Nothing,
                    Style::absolute([body_left, 0.0], [documents_width, size.height as f32]),
                    vec![self.render_documents(documents_width, list_width - body_left, page)],
                ),
            ],
        )
    }

    /// What the document area shows: the previewed file's document, else the active one;
    /// `Err` shows a note instead
    fn shown_document(&self) -> Result<&Document, &'static str> {
        let Some(file) = self.previewed() else {
            return self.active_document().ok_or("");
        };
        if let Some(index) = self.document_index(file) {
            return Ok(&self.documents[index]);
        }
        match &self.preview {
            Some(Preview {
                file: previewed,
                document: Some(document),
            }) if previewed == file => Ok(document),
            _ => Err("Can't preview it"),
        }
    }

    fn add_document(&mut self, document: Document) {
        document
            .handle
            .send_event(StandardEvent::UIEvent(UIEvent::WindowResized(
                self.document_size(),
            )));
        self.documents.push(document);
        self.set_active(Some(self.documents.len() - 1));
        self.set_pane(Pane::Document);
        self.hook.damage_treeview();
    }

    /// Takes the document out, keeping the others' order
    fn remove_document(&mut self, index: usize) -> Document {
        let document = self.documents.remove(index);
        self.active = self.active.and_then(|active| {
            // the next one (or the new last one) takes its place
            after_removal(active, index)
                .or_else(|| (self.documents.len().checked_sub(1)).map(|last| index.min(last)))
        });
        // its selector stays on its root if it was on this one
        if let Some(Element::Document(selected)) = self.selecting {
            self.selecting =
                Some(after_removal(selected, index).map_or(Element::Root, Element::Document));
        }
        if self.active.is_none() {
            self.pane = Pane::Files;
        }
        self.send_document_focus();
        self.hook.damage_treeview();
        document
    }

    fn set_active(&mut self, active: Option<usize>) {
        if let Some(document) = self.active_document() {
            document
                .handle
                .send_event(StandardEvent::FocusChanged(false));
        }
        self.active = active;
        self.send_document_focus();
    }

    /// Takes input in the pane (leaving its selector)
    fn set_pane(&mut self, pane: Pane) {
        self.selecting = None;
        self.pane = if self.active.is_some() {
            pane
        } else {
            Pane::Files
        };
        self.send_document_focus();
    }

    /// Tells the active document whether it has the keys, and the node which wl surface does
    fn send_document_focus(&mut self) {
        self.fit_documents();
        let has_keys = self.pane == Pane::Document && self.selecting.is_none();
        if let Some(document) = self.active_document() {
            document
                .handle
                .send_event(StandardEvent::FocusChanged(has_keys));
        }
        let wl = self
            .active_document()
            .filter(|_| has_keys)
            .and_then(|document| document.wl);
        self.hook
            .request(StandardRequest::WlKeyboardFocus(wl).into());
        // the focus path changed
        self.hook.damage_treeview();
    }

    /// Starts or stops selecting in its own selector
    fn set_selecting(&mut self, selecting: Option<Element>) {
        if let Some(Element::Document(index)) = selecting {
            self.set_active(Some(index));
        }
        self.selecting = selecting;
        self.send_document_focus();
        self.hook.damage_window();
    }

    /// Enter: takes input in the selected element (the file list, or a document)
    fn confirm(&mut self, selected: Element) {
        self.selecting = None;
        match selected {
            Element::Root => self.set_pane(Pane::Files),
            Element::Document(index) => {
                self.set_active(Some(index));
                self.set_pane(Pane::Document);
            }
        }
    }

    /// A key in its own selector (its root, then one document per child); traversal keys are the root's
    fn handle_selector_key(&mut self, selected: Element, key: KeySymbol, ui_event: UIEvent) {
        // on the selected element: a document closes here, the rest is the file manager's node's
        if let Some(request) = standard_keybind_request(&ui_event) {
            match (selected, request) {
                (Element::Document(index), NodeRequest::Close) => {
                    self.close_document(index);
                    self.set_selecting(Some(Element::Root));
                }
                (_, request) => self.hook.request(request),
            }
            return;
        }
        if matches!(key, KeySymbol::Enter) {
            self.confirm(selected);
            return;
        }
        // documents have no inner trees to collapse
        if matches!(key, KeySymbol::Char(' ')) {
            return;
        }
        // any other key goes into the selected element
        self.confirm(selected);
        self.handle_key(ui_event);
    }

    fn active_document(&self) -> Option<&Document> {
        self.documents.get(self.active?)
    }

    /// A standard keybind in the file list; returns whether it was one
    fn handle_files_keybind(&self, ui_event: &UIEvent) -> bool {
        handle_standard_keybinds(ui_event, &self.hook)
    }

    fn handle_key(&mut self, ui_event: UIEvent) {
        if let Some(selected) = self.selecting {
            // releases, and modifiers on their own, stay in the selector
            if let UIEvent::Key {
                symbol: Some(key),
                pressed: true,
                ..
            } = ui_event
            {
                self.handle_selector_key(selected, key, ui_event);
            }
            return;
        }
        let UIEvent::Key {
            symbol: Some(key),
            modifiers,
            pressed: true,
            ..
        } = ui_event
        else {
            match self.pane {
                Pane::Document => {
                    if let Some(document) = self.active_document() {
                        document.handle.send_event(StandardEvent::UIEvent(ui_event));
                    }
                }
                // eg swipes
                Pane::Files => {
                    self.handle_files_keybind(&ui_event);
                }
            }
            return;
        };
        self.status = None;
        // the selected file is previewed again
        self.hovered = None;

        // Ctrl+Tab switches between the file list and the document
        if modifiers == KeyModifiers::CTRL && matches!(key, KeySymbol::Char('\t')) {
            self.set_pane(match self.pane {
                Pane::Files => Pane::Document,
                Pane::Document => Pane::Files,
            });
            return;
        }

        match self.pane {
            // the document handles its own standard keybinds (eg Ctrl+W closes it)
            Pane::Document => {
                if let Some(document) = self.active_document() {
                    document.handle.send_event(StandardEvent::UIEvent(ui_event));
                }
            }
            Pane::Files => {
                if self.handle_files_keybind(&ui_event) {
                    return;
                }
                if modifiers != KeyModifiers::NONE {
                    return;
                }
                // vim's too
                let key = match key {
                    KeySymbol::Char('k') => KeySymbol::ArrowKeyUp,
                    KeySymbol::Char('j') => KeySymbol::ArrowKeyDown,
                    KeySymbol::Char('h') => KeySymbol::ArrowKeyLeft,
                    KeySymbol::Char('l') => KeySymbol::ArrowKeyRight,
                    key => key,
                };
                let (rows, area) = (self.rows(), self.list_area());
                let action = self.list.handle_key(&rows, key, &area);
                self.list_action(action);
            }
        }
    }

    fn handle_mouse(&mut self, mut mouse_event: MouseEvent) {
        let list_width = f64::from(self.list_width());
        let [x, y] = mouse_event.position;
        let in_header = y < f64::from(row_height());
        let in_list = x < list_width && (in_header || !self.is_list_collapsed());
        // before a press collapses the list
        let body_left = f64::from(self.body_left());

        let (rows, area) = (self.rows(), self.list_area());
        let action = if in_list && !in_header {
            self.list.handle_mouse(&rows, &mouse_event, &area)
        } else {
            // off the list: no row is hovered
            let away = MouseEvent {
                kind: MouseEventKind::Motion,
                position: [-1.0, -1.0],
                ..mouse_event
            };
            self.list.handle_mouse(&rows, &away, &area);
            TreeAction::Ignored
        };
        self.hovered = self.list.hovered();

        if !in_list {
            if let MouseEventKind::Button { pressed: true, .. } = mouse_event.kind {
                self.set_pane(Pane::Document);
            }
            if let Some(document) = self.active_document() {
                mouse_event.position = [x - body_left, y - f64::from(row_height())];
                document
                    .handle
                    .send_event(StandardEvent::UIEvent(UIEvent::Mouse(mouse_event)));
            }
            return;
        }

        match mouse_event.kind {
            MouseEventKind::Button {
                button: ui::BTN_LEFT,
                pressed: true,
            } => {
                if in_header && x < f64::from(PAD + INDENT) {
                    self.toggle_list();
                    return;
                }
                self.set_pane(Pane::Files);
                self.list_action(action);
            }
            MouseEventKind::Button { .. }
            | MouseEventKind::Motion
            | MouseEventKind::Scroll { .. } => {}
        }
    }

    fn render_list(&self, width: f32, collapsed: bool) -> UITree {
        let toggle = if collapsed { '▴' } else { '▾' };
        let header_row = Rows::with_height(0.0, row_height());
        // the clickable area (`handle_mouse`)
        let toggle = header_row
            .row(
                0,
                PAD + INDENT,
                None,
                vec![header_row.text(ui::text(toggle, self.palette.fg), PAD, PAD + INDENT)],
            )
            .with_pointer();
        let title = header_row.text(
            ui::text(ui::one_line(&self.title()), self.palette.inactive),
            PAD + INDENT,
            width,
        );
        let header = header_row.row(
            0,
            width,
            Some(ui::bg(&settings::get().palette)),
            vec![toggle, title],
        );
        if collapsed {
            return UITree::new_styled(UIElement::Nothing, Style::full_size(), vec![header]);
        }
        let mut rows = vec![header];
        let area = TreeArea {
            width,
            ..self.list_area()
        };
        rows.extend(
            self.list
                .draw(&self.rows(), &area, self.pane == Pane::Files),
        );
        UITree::new_styled(
            UIElement::Backgrounded(ui::panel_bg(&settings::get().palette)),
            Style::full_size(),
            rows,
        )
    }

    /// The open documents' names (right of `header_left`), then the document `page` shows (focus's if it's the
    /// file manager itself)
    fn render_documents(&self, width: f32, header_left: f32, page: Element) -> UITree {
        let highlighted = match page {
            Element::Document(index) => Some(index),
            Element::Root => self.active,
        };
        let header = match &self.status {
            Some(status) => vec![(status.clone(), settings::ERROR)],
            None if self.documents.is_empty() => vec![(
                "Open a file (Enter or click)".to_string(),
                self.palette.inactive,
            )],
            None => self
                .documents
                .iter()
                .enumerate()
                .map(|(index, document)| {
                    let name = ui::one_line(document.handle.get_treeview().tree.get_root_value());
                    let color = if Some(index) == highlighted {
                        self.palette.accent
                    } else {
                        self.palette.inactive
                    };
                    (format!(" {name} "), color)
                })
                .collect(),
        };
        let header_row = Rows::with_height(0.0, row_height());
        let header = UITree::new_styled(
            UIElement::Backgrounded(ui::bg(&settings::get().palette)),
            header_row.style(0, header_left, width - header_left),
            vec![header_row.text(ui::spans(header), PAD, width - header_left)],
        );

        let size = DisplayContainerSize::new(
            width.to_px(),
            self.size.height.saturating_sub(row_height().to_px()),
        );
        let body = if let Element::Document(index) = page
            && page != self.page()
        {
            self.documents[index].handle.get_surface()
        } else if let Some((swipe, from, to)) = self.swiped_documents() {
            let surface = |document: &Document| document.handle.get_surface();
            swipe::slide(
                size,
                swipe.vertical,
                swipe.progress,
                surface(from),
                to.map(surface),
            )
        } else {
            match self.shown_document() {
                Ok(document) => document.handle.get_surface(),
                Err(note) => UITree::new_styled(
                    UIElement::Backgrounded(ui::bg(&settings::get().palette)),
                    Style::full_size(),
                    vec![header_row.text(
                        ui::text(note, self.palette.inactive),
                        PAD,
                        size.width as f32,
                    )],
                ),
            }
        };
        let body = UITree::new_styled(
            UIElement::Nothing,
            Style::absolute([0.0, row_height()], [size.width as f32, size.height as f32]),
            vec![body],
        );
        UITree::new_styled(UIElement::Nothing, Style::full_size(), vec![header, body])
    }
}
impl StandardApplet for FileManagerApplet {
    fn command(&mut self, name: &str, args: Vec<Value>) -> CommandResult {
        let path = |path: &Path| Value::String(path.to_string_lossy().into_owned());
        Ok(match name {
            "root" => path(&self.root),
            "selected" => self
                .selected_entry()
                .map_or(Value::Nil, |entry| path(&entry.path)),
            "open" => {
                self.open(PathBuf::from(command::string_arg(&args, 0)?));
                self.hook.damage_window();
                Value::Nil
            }
            _ => return Err(command::unknown(name)),
        })
    }

    fn handle_standard_event(&mut self, standard_event: StandardEvent) {
        match standard_event {
            StandardEvent::UIEvent(UIEvent::WindowResized(size)) => {
                self.size = size;
                self.resize_documents();
            }
            StandardEvent::UIEvent(UIEvent::Mouse(mouse_event)) => self.handle_mouse(mouse_event),
            StandardEvent::UIEvent(ui_event @ UIEvent::Key { .. }) => self.handle_key(ui_event),
            StandardEvent::Directory(directory) if self.follows_directory => {
                let Some(root) = directory.or_else(|| std::env::current_dir().ok()) else {
                    return;
                };
                self.root = root;
                self.expanded.clear();
                self.rebuild_entries();
                self.hook.damage_treeview();
            }
            StandardEvent::Swipe(view) => self.swipe = view,
            _ => return,
        }
        self.hook.damage_window();
    }

    fn settings_changed(&mut self, settings: &Settings) {
        self.palette = settings.palette.clone();
        // the documents are under a header as tall as a row, which the font size sets
        self.resize_documents();
    }

    fn update(&mut self) {
        self.update_preview();
    }

    /// A PDF viewer process ended
    fn wake(&mut self) {
        while let Ok(pid) = self.exited.try_recv() {
            self.starting.retain(|&(starting, _)| starting != pid);
        }
        self.hook.damage_treeview();
    }

    /// The PDF viewer's windows, for the PDFs it was started for
    fn awaiting_wl(&self) -> Vec<AwaitedWl> {
        self.starting
            .iter()
            .map(|&(pid, _)| AwaitedWl { pid, app_id: None })
            .collect()
    }

    /// The PDF viewer's window for a PDF becomes its document
    fn take_wl_surface(&mut self, surface: NewWlSurface) -> Result<(), Box<NewWlSurface>> {
        let Some(index) = self
            .starting
            .iter()
            .position(|&(pid, _)| surface.pid == Some(pid))
        else {
            return Err(Box::new(surface));
        };
        let (_, file) = self.starting.remove(index);
        self.status = None;
        let wl = Some(surface.surface_id);
        let (id, handle) = self
            .hook
            .embed(WlSurfaceApplet::get_boxed_initiator(surface));
        self.add_document(Document {
            id,
            handle,
            file,
            wl,
        });
        self.hook.damage_window();
        Ok(())
    }

    /// Asks its wl clients (eg Zathura) to close too, since nothing else shows their windows
    fn close_requested(&mut self, _with_children: bool) -> bool {
        for document in self
            .documents
            .iter()
            .filter(|document| document.wl.is_some())
        {
            document.handle.send_event(StandardEvent::CloseRequest {
                with_children: false,
            });
        }
        true
    }

    /// Asks its wl clients to close and deactivates its other documents; they are restored with it
    fn deactivate(&mut self) {
        for document in &self.documents {
            document.handle.send_event(match document.wl {
                Some(_) => StandardEvent::CloseRequest {
                    with_children: false,
                },
                None => StandardEvent::Deactivate,
            });
        }
    }

    /// A swipe to or from the file manager itself slides whole pages; between documents, only them
    /// (`render_documents`)
    fn get_window_standard_applet(&self, container_size: DisplayContainerSize) -> UITree {
        match self.swiped_pages() {
            Some((swipe, from, to)) if from == Element::Root || to == Some(Element::Root) => {
                swipe::slide(
                    container_size,
                    swipe.vertical,
                    swipe.progress,
                    self.render_page(container_size, from),
                    to.map(|to| self.render_page(container_size, to)),
                )
            }
            _ => self.render_page(container_size, self.page()),
        }
    }

    /// The root is the file manager; each open document is a child
    fn get_treeview(&self) -> WorldTree<String> {
        WorldTree::World(Box::new(RecursiveTreeNode::new(
            WorldTree::Base(self.title()),
            self.documents
                .iter()
                .map(|document| RecursiveTreeNode::from_value(document.handle.get_treeview().tree))
                .collect(),
        )))
    }

    /// Its root (none if it follows its tree's directory), and its documents as its inner tree's children,
    /// but not which is active
    fn save(&self) -> Option<SavedApplet> {
        let args = if self.follows_directory {
            Vec::new()
        } else {
            let root = std::path::absolute(&self.root).ok()?;
            vec![root.to_string_lossy().into_owned()]
        };
        let children = self
            .documents
            .iter()
            .filter_map(|document| {
                Some(SavedTree {
                    main: Some(document.handle.get_treeview().saved?),
                    ..SavedTree::default()
                })
            })
            .collect();
        let inner = SavedTree {
            children,
            ..SavedTree::default()
        };
        Some(session::saved_with_inner("file_manager", args, inner))
    }

    /// On the selected element while selecting; otherwise inside the active document while the document pane has
    /// the keys, or inside the file manager itself (the file list)
    fn get_focus_path(&self) -> WorldTreePath {
        match (self.selecting, self.active_document()) {
            (Some(Element::Document(index)), _) => {
                WorldTreePath::from_tree_path(&TreeNodePath(vec![index]))
            }
            (None, Some(document)) if self.pane == Pane::Document => WorldTreePath::join(
                &TreeNodePath(vec![self.active.expect("has an active document")]),
                &document.handle.get_treeview().focus,
            ),
            _ => WorldTreePath::root(),
        }
    }

    fn is_traversing(&self) -> bool {
        self.selecting.is_some()
    }

    /// Selects the root (`[]`, eg `e` into it) or a document (`[Child(i)]`), or goes inside a document for longer paths
    fn focus(&mut self, path: &WorldTreePath) {
        match path.split_world() {
            (TreeNodePath(node_path), inner)
                if let &[index] = node_path.as_slice()
                    && index < self.documents.len() =>
            {
                match inner {
                    None => self.set_selecting(Some(Element::Document(index))),
                    Some(inner) => {
                        self.confirm(Element::Document(index));
                        self.documents[index]
                            .handle
                            .send_event(StandardEvent::Focus(inner));
                    }
                }
            }
            _ => self.set_selecting(Some(Element::Root)),
        }
        self.hook.damage_window();
        self.hook.damage_treeview();
    }

    /// Closes a document (`[Child(i)]`), like Ctrl+W on it in its selector
    fn node_action(&mut self, path: &WorldTreePath, action: NodeAction) {
        if action == NodeAction::Close
            && let [Step::Child(index)] = *path.0
            && index < self.documents.len()
        {
            self.close_document(index);
            if self.selecting.is_some() {
                self.set_selecting(Some(Element::Root));
            }
            self.hook.damage_window();
        }
    }

    /// A document (with everything inside it); the root plucks the file manager itself
    fn pluck(&mut self, path: &WorldTreePath) -> Answer<Option<DetachedTree>> {
        let index = match path.0.first() {
            Some(&Step::Child(index)) if index < self.documents.len() => index,
            _ => return Answer::Now(None),
        };
        let document = self.remove_document(index);
        self.hook.damage_window();
        let mut tree = DetachedTree::leaf(document.handle.detach());
        tree.wl_surface = document.wl;
        Answer::Now(Some(tree))
    }

    /// Becomes a document; trees with children or wl surfaces are given back
    fn place(
        &mut self,
        _path: &WorldTreePath,
        _position: SpawnPosition,
        tree: DetachedTree,
    ) -> Answer<Result<(), DetachedTree>> {
        // TODO: wl surfaces inside inner trees; children of documents
        if tree.main.is_none() || tree.wl_surface.is_some() || !tree.children.is_empty() {
            return Answer::Now(Err(tree));
        }
        let (id, handle) = self.hook.embed_detached(tree.main.expect("checked above"));
        self.add_document(Document {
            id,
            handle,
            file: None,
            wl: None,
        });
        self.hook.damage_window();
        Answer::Now(Ok(()))
    }

    fn handle_embedded_request(&mut self, id: EmbeddedId, request: NodeRequest) {
        let Some(index) = self.documents.iter().position(|document| document.id == id) else {
            // the preview's surface may have changed
            if self
                .preview
                .as_ref()
                .and_then(|preview| preview.document.as_ref())
                .is_some_and(|document| document.id == id)
            {
                self.hook.damage_window();
            }
            return;
        };
        match request {
            NodeRequest::Standard(StandardRequest::Damage(_)) => {}
            NodeRequest::Standard(StandardRequest::Quit) => self.hook.quit(),
            // its path is inside its own inner tree, which is child `index` of this one
            NodeRequest::Standard(StandardRequest::RequestPluck(path)) => self.hook.request(
                StandardRequest::RequestPluck(WorldTreePath::join(
                    &TreeNodePath(vec![index]),
                    &path,
                ))
                .into(),
            ),
            NodeRequest::Standard(StandardRequest::RequestPlace(path, position)) => {
                self.hook.request(
                    StandardRequest::RequestPlace(
                        WorldTreePath::join(&TreeNodePath(vec![index]), &path),
                        position,
                    )
                    .into(),
                )
            }
            // documents are in the file manager's directory
            NodeRequest::GetDirectory => {
                self.documents[index]
                    .handle
                    .send_event(StandardEvent::Directory(Some(self.root.clone())));
                return;
            }
            NodeRequest::Standard(StandardRequest::GetSettings) => {
                self.documents[index]
                    .handle
                    .send_event(StandardEvent::SettingsChanged(Box::new(Settings::clone(
                        &settings::get(),
                    ))));
                return;
            }
            NodeRequest::Standard(_) => return,
            // documents can't hold children, be wrapped or hold wl surfaces or opened applets here, so this node does
            request @ (NodeRequest::AddChild(_)
            | NodeRequest::Wrap(_)
            | NodeRequest::Run(_)
            | NodeRequest::RunSibling(_)
            | NodeRequest::AddWlSurface(_)
            | NodeRequest::Open(_)
            | NodeRequest::OpenSibling(_)
            | NodeRequest::FocusSelf) => {
                self.hook.request(request);
            }
            // TODO: a placed group dissolving here loses its contents (they'd need to be the node's children)
            NodeRequest::SwapSibling(_)
            | NodeRequest::ToggleHalf
            | NodeRequest::Unwrap(_)
            | NodeRequest::StartWl(_)
            | NodeRequest::Replace(_) => {
                return;
            }
            NodeRequest::Close => {
                // dropping the handle ends it
                self.remove_document(index);
            }
        }
        // a document's surface or title may have changed
        self.hook.damage_window();
        self.hook.damage_treeview();
    }
}

/// The file a saved document shows: a code editor's, or a PDF its wl client (eg Zathura) was started with
fn saved_file(saved: &SavedApplet) -> Option<PathBuf> {
    match saved {
        SavedApplet::Spawner { name, args, .. } if name == "code_editor" => {
            args.first().map(PathBuf::from)
        }
        SavedApplet::Wl(wl) => wl
            .argv
            .last()
            .map(PathBuf::from)
            .filter(|file| is_pdf(file)),
        SavedApplet::Spawner { .. } => None,
    }
}

/// Where index `at` of a list is once the item at `removed` is taken out of it; `None` if it was that item
fn after_removal(at: usize, removed: usize) -> Option<usize> {
    match at.cmp(&removed) {
        std::cmp::Ordering::Less => Some(at),
        std::cmp::Ordering::Equal => None,
        std::cmp::Ordering::Greater => Some(at - 1),
    }
}

/// The entry to select after the entries change from `old`'s: itself, else its folder that is still shown (eg collapsed
/// over it), else the first
fn kept_selection(old: Option<&Path>, entries: &[Entry]) -> Option<PathBuf> {
    old.into_iter()
        .flat_map(Path::ancestors)
        .chain(entries.first().map(|entry| entry.path.as_path()))
        .find(|path| entries.iter().any(|entry| entry.path == *path))
        .map(Path::to_path_buf)
}

/// Directories first, then files, each sorted by name; hidden files are skipped
fn push_entries(dir: &Path, depth: usize, expanded: &HashSet<PathBuf>, entries: &mut Vec<Entry>) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<(bool, PathBuf)> = read_dir
        .filter_map(Result::ok)
        .filter(|child| !child.file_name().to_string_lossy().starts_with('.'))
        .map(|child| (child.path().is_dir(), child.path()))
        .collect();
    children.sort_by(|(a_dir, a), (b_dir, b)| b_dir.cmp(a_dir).then_with(|| a.cmp(b)));

    for (is_dir, path) in children {
        let expand = is_dir && expanded.contains(&path);
        entries.push(Entry {
            path: path.clone(),
            depth,
            is_dir,
        });
        if expand {
            push_entries(&path, depth + 1, expanded, entries);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Entry, after_removal, kept_selection};
    use std::path::{Path, PathBuf};

    fn entry(path: &str) -> Entry {
        Entry {
            path: PathBuf::from(path),
            depth: 0,
            is_dir: false,
        }
    }

    /// A folder collapsed over the selected file: the folder is selected, not the first entry
    #[test]
    fn selection_falls_to_its_folder() {
        let entries = [entry("/r/a"), entry("/r/src"), entry("/r/z")];
        let kept = |old: &str| kept_selection(Some(Path::new(old)), &entries);
        assert_eq!(kept("/r/z"), Some(PathBuf::from("/r/z")));
        assert_eq!(kept("/r/src/inner/c.rs"), Some(PathBuf::from("/r/src")));
        assert_eq!(kept("/elsewhere"), Some(PathBuf::from("/r/a")));
        assert_eq!(kept_selection(None, &entries), Some(PathBuf::from("/r/a")));
        assert_eq!(kept_selection(None, &[]), None);
    }

    /// What pointed past a removed document moves down with it; what pointed at it is none
    #[test]
    fn indices_after_a_removal() {
        assert_eq!(after_removal(0, 1), Some(0));
        assert_eq!(after_removal(1, 1), None);
        assert_eq!(after_removal(2, 1), Some(1));
    }
}
