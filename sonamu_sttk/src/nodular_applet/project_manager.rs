//! The project manager (#112, Super+P): the stored projects' tree, like a file explorer. Enter turns its tab into a
//! link to the selected project (Ctrl+Enter goes to a link that has it open); it also makes, renames, deletes and
//! (dragged) moves them.

use crate::{
    nodular_applet::{
        AppletContext, AppletSpawner, AppletSpawnerTrait, NodeRequest, NodularAppletInitializer,
        StandardApplet, node_tree::GROUP_ICON, project_link,
    },
    project_store::{ProjectId, ProjectMeta, ProjectStore, ProjectTree},
    standard_keybinds::handle_standard_keybinds,
    ui::{
        self, PAD, Rows,
        fields::{Edit, TextInput},
        row_height,
        tree_list::{DropZone, TreeAction, TreeArea, TreeList, TreeRow},
    },
};
use sonamu_common::{
    command,
    sap::{packets::StandardEvent, session::SavedApplet},
    settings,
    utils::tree::world_tree::WorldTree,
};
use sonamu_ui::{
    display_units::{DisplayContainerSize, ToPx},
    ui_element::{UIElement, UITree},
    ui_event::{KeyModifiers, KeySymbol, MouseEvent, MouseEventKind, UIEvent},
};
use std::collections::HashMap;

/// Its spawner's name; also the keybind command opening it
pub const SPAWNER: &str = "projects";
const LABEL: &str = "Projects";
/// Evdev's Delete (`KeySymbol` has none)
const KEY_DELETE: u32 = 111;
const OPEN: &str = "It's open: rename it in its overview (r)";
const HINT: &str =
    "Enter open · Ctrl+Enter go to open · Ctrl+N new · Ctrl+R rename · Delete · drag to move";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    /// Makes a project named after the filter, under the root, and opens it
    New,
    Project(ProjectId),
}

pub struct ProjectManagerApplet {
    hook: AppletContext,
    store: Option<ProjectStore>,
    tree: ProjectTree,
    /// One for each project in `tree` (`reload` reads both)
    metas: HashMap<ProjectId, ProjectMeta>,
    /// New projects go under it (eg the project it was opened in), unless under the selected one (Ctrl+N)
    parent: ProjectId,
    /// Typed text: shows the projects whose name has it (and their parents)
    filter: TextInput,
    rows: Vec<TreeRow<Row>>,
    /// Typing goes to the filter, so numbers don't move
    list: TreeList<Row>,
    renaming: Option<TextInput>,
    /// Asked once to delete this project (with its sub-projects)
    deleting: Option<(ProjectId, bool)>,
    /// Shown instead of the hint until the next key
    message: Option<String>,
    size: DisplayContainerSize,
}
impl ProjectManagerApplet {
    /// New projects go under `parent`
    pub fn initializer(parent: ProjectId) -> NodularAppletInitializer {
        NodularAppletInitializer::new(move |hook| {
            let mut manager = Self {
                hook,
                store: project_link::store(),
                tree: ProjectTree::default(),
                metas: HashMap::new(),
                parent,
                filter: TextInput::new(String::new()),
                rows: Vec::new(),
                list: TreeList::new(false).draggable(),
                renaming: None,
                deleting: None,
                message: None,
                size: DisplayContainerSize::new(800, 600),
            };
            manager.reload();
            Box::new(manager) as Box<dyn StandardApplet>
        })
    }

    pub fn get_applet_spawner() -> AppletSpawner {
        struct Spawner;
        impl AppletSpawnerTrait for Spawner {
            /// Args: the project new ones go under (none: the root)
            fn create_initializer(&self, args: &[&str]) -> Option<NodularAppletInitializer> {
                let parent = match args {
                    [] => ProjectId::ROOT,
                    [parent] => parent.parse().ok()?,
                    _ => return None,
                };
                Some(ProjectManagerApplet::initializer(parent))
            }

            fn duplicate(&self) -> AppletSpawner {
                Box::new(Self)
            }
        }
        Box::new(Spawner)
    }

    /// Reads the projects again
    fn reload(&mut self) {
        let Some(store) = &self.store else {
            self.message = Some("No project store ($SONAMU_PROJECTS is empty)".to_string());
            return;
        };
        self.tree = store.load_tree();
        self.metas = self
            .tree
            .descendants()
            .into_iter()
            .map(|id| {
                let meta = store.load_meta(id).unwrap_or_else(|| ProjectMeta {
                    name: id.to_string(),
                    ..ProjectMeta::default()
                });
                (id, meta)
            })
            .collect();
        self.update_rows();
    }

    fn update_rows(&mut self) {
        let filter = self.filter.text.to_lowercase();
        let selected = self.list.selected().copied();
        self.rows = vec![TreeRow::new(Row::New, 0, self.new_label())];
        self.push_rows(&self.tree.children.clone(), 0, &filter);
        // kept if still shown, else the first match
        let selected = selected
            .filter(|selected| self.rows.iter().any(|row| row.id == *selected))
            .unwrap_or_else(|| {
                self.rows[usize::from(!filter.is_empty() && self.rows.len() > 1)].id
            });
        self.list
            .set_selected(Some(selected), &self.rows, &self.area());
    }

    /// The projects at `depth` with a match in their subtree, each with its icon in its color, open ones marked
    fn push_rows(&mut self, projects: &[ProjectTree], depth: usize, filter: &str) -> bool {
        let palette = settings::get().palette.clone();
        let mut any = false;
        for project in projects {
            let index = self.rows.len();
            let meta = &self.metas[&project.id];
            let icon = meta.icon.clone().unwrap_or_else(|| GROUP_ICON.to_string());
            let color = meta.color;
            self.rows.push(TreeRow {
                color,
                mark: project_link::loaded(project.id)
                    .then(|| ("\u{25cf}".to_string(), color.unwrap_or(palette.fg))),
                ..TreeRow::new(
                    Row::Project(project.id),
                    depth,
                    format!("{icon} {}", meta.name),
                )
            });
            let matches = meta.name.to_lowercase().contains(filter);
            if self.push_rows(&project.children, depth + 1, filter) || matches {
                any = true;
            } else {
                self.rows.truncate(index);
            }
        }
        any
    }

    fn new_label(&self) -> String {
        match self.filter.text.trim() {
            "" => "+ New project".to_string(),
            name => format!("+ New project \u{201c}{name}\u{201d}"),
        }
    }

    fn selected_project(&self) -> Option<ProjectId> {
        match self.list.selected()? {
            Row::Project(id) => Some(*id),
            Row::New => None,
        }
    }

    /// The list, below the header
    fn area(&self) -> TreeArea {
        TreeArea {
            left: 0.0,
            top: row_height(),
            width: self.size.width as f32,
            height: self.size.height as f32 - row_height(),
        }
    }

    /// Selects `id`, scrolled into view
    fn select(&mut self, id: ProjectId) {
        let area = self.area();
        self.list
            .set_selected(Some(Row::Project(id)), &self.rows, &area);
    }

    /// Opens the selected project, or makes one (`+ New project`) and opens it
    fn open_row(&mut self, row: Row) {
        match row {
            Row::Project(id) => self.open(id),
            Row::New => {
                if let Some(id) = self.create(self.parent) {
                    self.open(id);
                }
            }
        }
    }

    /// Focuses a link that has the project open and closes its tab, else opens it
    fn go_to(&mut self, row: Row) {
        match row {
            Row::Project(id) if let Some(link) = project_link::open_link(id) => {
                command::send(link, "focus", Vec::new());
                self.hook.request(NodeRequest::Close);
            }
            row => self.open_row(row),
        }
    }

    /// Moves the dragged project next to or into the one it was dropped on
    /// (`+ New project`: makes one there, to be named)
    fn drop(&mut self, dragged: Row, onto: Row, zone: DropZone) {
        let Row::Project(to) = onto else {
            return;
        };
        let dropped = match dragged {
            Row::Project(id) => project_link::move_project(id, to, zone).map(|()| None),
            Row::New => project_link::create_at(to, zone, self.new_name()).map(Some),
        };
        self.reload();
        match dropped {
            Ok(Some(new)) => self.name_new(new),
            Ok(None) => {}
            Err(err) => self.message = Some(err),
        }
    }

    /// The filter's text, else a default
    fn new_name(&self) -> &str {
        match self.filter.text.trim() {
            "" => "Project",
            name => name,
        }
    }

    /// Selects the new project, unfiltered, and starts renaming it
    fn name_new(&mut self, id: ProjectId) {
        self.filter = TextInput::new(String::new());
        self.update_rows();
        // gone again if the store's tree was changed underneath (eg by another manager)
        let Some(meta) = self.metas.get(&id) else {
            return;
        };
        let name = meta.name.clone();
        self.select(id);
        self.renaming = Some(TextInput::selected(name));
    }

    /// Turns its tab into a link to the project
    fn open(&mut self, id: ProjectId) {
        match project_link::link(id) {
            Some(link) => self.hook.request(NodeRequest::Replace(link)),
            None => self.message = Some("Couldn't open it".to_string()),
        }
    }

    /// A new project under `parent`, named after the filter
    fn create(&mut self, parent: ProjectId) -> Option<ProjectId> {
        let store = self.store.as_ref()?;
        let meta = ProjectMeta {
            name: self.new_name().to_string(),
            ..ProjectMeta::default()
        };
        // the store's latest tree, which another manager may have changed
        let mut tree = store.load_tree();
        let created = store.create(&mut tree, parent, &meta);
        self.reload();
        created
            .inspect_err(|err| self.message = Some(format!("Couldn't make it: {err}")))
            .ok()
    }

    /// Whether it or (`with_children`) a sub-project is open, which renaming or deleting it here would undo
    fn open_in(&self, id: ProjectId, with_children: bool) -> bool {
        let mut ids = vec![id];
        if with_children {
            ids.extend(subtree(&self.tree, id).map_or_else(Vec::new, ProjectTree::descendants));
        }
        ids.into_iter().any(project_link::loaded)
    }

    fn rename(&mut self, id: ProjectId, name: String) {
        let Some(store) = &self.store else {
            return;
        };
        // opened while its name was typed: its host would write its own name back
        if self.open_in(id, false) {
            self.message = Some(OPEN.to_string());
            return;
        }
        let meta = ProjectMeta {
            name,
            ..store.load_meta(id).unwrap_or_default()
        };
        match store.save_meta(id, &meta) {
            Ok(()) => {
                project_link::forget_written(id);
                self.metas.insert(id, meta);
                // its row shows the name
                self.update_rows();
            }
            Err(err) => self.message = Some(format!("Couldn't rename it: {err}")),
        }
    }

    fn delete(&mut self, id: ProjectId, with_children: bool) {
        if self.deleting != Some((id, with_children)) {
            self.deleting = Some((id, with_children));
            let what = if with_children {
                "it and its sub-projects"
            } else {
                "it (sub-projects move up)"
            };
            self.message = Some(format!("Press again to move {what} to the trash"));
            return;
        }
        self.deleting = None;
        let Some(store) = &self.store else {
            return;
        };
        if let Err(err) = store.trash(&mut store.load_tree(), id, with_children) {
            self.message = Some(format!("Couldn't delete it: {err}"));
        }
        self.reload();
    }

    fn handle_key(&mut self, key: KeySymbol, modifiers: KeyModifiers, raw_keycode: u32) {
        let deleting = self.deleting.take();
        self.message = None;
        if let Some(mut renaming) = self.renaming.take() {
            match renaming.handle_key(key, modifiers) {
                Edit::Commit => {
                    let name = renaming.text.trim();
                    if let (Some(id), false) = (self.selected_project(), name.is_empty()) {
                        self.rename(id, name.to_string());
                    }
                }
                Edit::Cancel => {}
                Edit::Changed | Edit::Moved | Edit::Ignored => self.renaming = Some(renaming),
            }
            return;
        }
        let selected = self.selected_project();
        if raw_keycode == KEY_DELETE {
            self.deleting = deleting;
            match selected {
                Some(id) if self.open_in(id, modifiers.shift) => {
                    self.message = Some("Close its links first".to_string());
                }
                Some(id) => self.delete(id, modifiers.shift),
                None => {}
            }
            return;
        }
        match key {
            KeySymbol::Enter if modifiers.ctrl => {
                if let Some(&row) = self.list.selected() {
                    self.go_to(row);
                }
            }
            // Left/Right move in the filter
            KeySymbol::ArrowKeyUp
            | KeySymbol::ArrowKeyDown
            | KeySymbol::PageUp
            | KeySymbol::PageDown
            | KeySymbol::Enter => {
                let area = self.area();
                if let TreeAction::Open(row) = self.list.handle_key(&self.rows, key, &area) {
                    self.open_row(row);
                }
            }
            KeySymbol::Escape if self.filter.text.is_empty() => {
                self.hook.request(NodeRequest::Close);
            }
            KeySymbol::Char('n') if modifiers.ctrl => {
                if let Some(id) = self.create(selected.unwrap_or(self.parent)) {
                    self.name_new(id);
                }
            }
            KeySymbol::Char('r') if modifiers.ctrl => match selected {
                Some(id) if self.open_in(id, false) => self.message = Some(OPEN.to_string()),
                Some(id) => {
                    self.renaming =
                        (self.metas.get(&id)).map(|meta| TextInput::selected(meta.name.clone()));
                }
                None => {}
            },
            _ if modifiers.ctrl || modifiers.alt || modifiers.logo => {}
            _ => {
                if self.filter.handle_key(key, modifiers) == Edit::Cancel {
                    self.filter = TextInput::new(String::new());
                }
                self.update_rows();
            }
        }
    }

    /// Columns the filter has, in the header's first third
    fn filter_columns(&self) -> usize {
        ((self.size.width as f32 / 3.0 - PAD) / ui::char_width()).to_px() as usize
    }

    /// A press in the filter or the name being typed puts its cursor there; whether it was
    fn click_field(&mut self, event: &MouseEvent) -> bool {
        let MouseEventKind::Button {
            button: ui::BTN_LEFT,
            pressed: true,
        } = event.kind
        else {
            return false;
        };
        let [x, y] = event.position.map(|at| at as f32);
        if y < row_height() && x < self.size.width as f32 / 3.0 {
            let columns = self.filter_columns();
            self.filter.click(x - PAD, columns);
            return self.renaming.is_none();
        }
        let area = self.area();
        let Some(index) = self.list.selected_index(&self.rows) else {
            return false;
        };
        let layout = self.list.layout(self.rows.len(), &area);
        let left = PAD + self.rows[index].depth as f32 * ui::INDENT;
        match &mut self.renaming {
            Some(renaming) if layout.row_at(f64::from(y)) == Some(index) => {
                renaming.click(x - left, usize::MAX);
                true
            }
            _ => false,
        }
    }

    fn handle_mouse(&mut self, event: &MouseEvent) {
        if self.click_field(event) {
            return;
        }
        let area = self.area();
        match self.list.handle_mouse(&self.rows, event, &area) {
            // a click on the selected row opens it
            TreeAction::Open(row) if self.renaming.is_none() => self.open_row(row),
            TreeAction::Drop {
                dragged,
                onto: Some(onto),
                zone,
            } => self.drop(dragged, onto, zone),
            TreeAction::Moved
                if matches!(event.kind, MouseEventKind::Button { pressed: true, .. }) =>
            {
                self.renaming = None;
            }
            _ => {}
        }
    }
}

/// The project's subtree in `tree`
fn subtree(tree: &ProjectTree, id: ProjectId) -> Option<&ProjectTree> {
    if tree.id == id {
        return Some(tree);
    }
    tree.children.iter().find_map(|child| subtree(child, id))
}

impl StandardApplet for ProjectManagerApplet {
    fn handle_standard_event(&mut self, standard_event: StandardEvent) {
        let StandardEvent::UIEvent(ui_event) = standard_event else {
            return;
        };
        if handle_standard_keybinds(&ui_event, &self.hook) {
            return;
        }
        match ui_event {
            UIEvent::WindowResized(size) => self.size = size,
            UIEvent::Key {
                symbol: Some(key),
                modifiers,
                raw_keycode,
                pressed: true,
            } => self.handle_key(key, modifiers, raw_keycode),
            UIEvent::Mouse(event) => self.handle_mouse(&event),
            _ => return,
        }
        self.hook.damage_window();
    }

    fn get_window_standard_applet(&self, size: DisplayContainerSize) -> UITree {
        let palette = settings::get().palette.clone();
        let width = size.width as f32;
        let header = Rows::with_height(0.0, row_height());
        let filter = if self.filter.text.is_empty() && self.renaming.is_none() {
            ui::text("Type to filter", palette.inactive)
        } else {
            (self.filter).element_within(self.renaming.is_none(), &palette, self.filter_columns())
        };
        let note = self.message.as_deref().unwrap_or(HINT);
        let mut children = vec![header.row(
            0,
            width,
            Some(ui::raised_bg(&palette)),
            vec![
                header.text(filter, PAD, width / 3.0).with_text_cursor(),
                header.text(ui::text(note, palette.inactive), width / 3.0, width - PAD),
            ],
        )];
        let area = self.area();
        let selected = self.list.selected_index(&self.rows);
        match (&self.renaming, selected) {
            // the name being typed in place of the selected row's
            (Some(renaming), Some(index)) => {
                let mut rows = self.rows.clone();
                rows[index].text.clear();
                rows[index].mark = None;
                children.extend(self.list.draw(&rows, &area, true));
                let left = PAD + rows[index].depth as f32 * ui::INDENT;
                let layout = self.list.layout(rows.len(), &area);
                children.push(UITree::new_styled(
                    UIElement::Nothing,
                    layout.style(index, 0.0, width),
                    vec![
                        layout
                            .text(renaming.element(true, &palette), left, width - PAD)
                            .with_text_cursor(),
                    ],
                ));
            }
            _ => children.extend(self.list.draw(&self.rows, &area, true)),
        }
        UITree::new(UIElement::Backgrounded(ui::bg(&palette)), children)
    }

    fn get_treeview(&self) -> WorldTree<String> {
        WorldTree::Base(LABEL.to_string())
    }

    fn save(&self) -> Option<SavedApplet> {
        let args = if self.parent == ProjectId::ROOT {
            Vec::new()
        } else {
            vec![self.parent.to_string()]
        };
        Some(SavedApplet::Spawner {
            name: SPAWNER.to_string(),
            args,
            inner: None,
        })
    }
}
