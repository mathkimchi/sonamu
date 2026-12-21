//! The project side view (#190): the project focus is in, in sections (setting `project_view.sections`): its part
//! of the tree, folder, sub-projects, Claude Code sessions and git branches

use super::{
    group_applet::{SubRow, sub_project_rows},
    project_link,
    project_watch::{ClaudeSession, FromWatcher, Git, Loaded, ToWatcher},
    treeview::{self, TreeviewAction, TreeviewRow, drop_target, node_items},
};
use crate::{
    project_store::{ProjectId, ViewState},
    ui::{
        self, Rows, file_tree,
        menu::{Menu, MenuEvent, MenuItem},
        tree_list::{TreeAction, TreeArea, TreeList, TreeRow},
    },
};
use sonamu_common::{
    sap::packets::NodeAction,
    settings::{self, Palette, ProjectViewSection as Section, Settings},
    utils::tree::world_tree::WorldTreePath,
};
use sonamu_ui::color::Color;
use sonamu_ui::{
    ui_element::{Style, UIElement, UITree},
    ui_event::{KeySymbol, MouseEvent, MouseEventKind},
};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::mpsc,
    time::SystemTime,
};

const NO_DIRECTORY: &str = "no directory — click to set";

/// A row of the view
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    /// The project's name; also what a git refusal says, below it
    Title,
    Status,
    Header(Section),
    /// A node of the tree, by its path in the world
    Node(WorldTreePath),
    /// A line telling why a section is empty
    Note(Section),
    /// The project has no directory: sets one
    SetDirectory(Section),
    File(PathBuf),
    NewSubProject,
    SubProject(ProjectId),
    NewSession,
    Session(String),
    Branch(String),
    Remotes,
    Remote(String),
}

/// What the view asks the root to do
pub enum ProjectAction {
    /// What the tree view's row would do (focus, fold, close, drag, its menu's)
    Tree(TreeviewAction),
    /// With what opens it, down the focus path, in the project's directory
    OpenFile(PathBuf),
    /// In the focused file manager, else a new one at the project's directory
    OpenInFileManager(PathBuf),
    /// A link to it, down the focus path
    OpenProject(ProjectId),
    /// `claude --resume` in a terminal; `None`: a new session
    Claude(Option<String>),
    /// Focuses the tile `claude` runs in
    FocusProcess(u32),
    /// The project's overview, setting its directory
    SetDirectory(ProjectId),
}

#[derive(Debug, Clone)]
enum Item {
    /// Toggles `project_view.tree_on_top` (on now?)
    TreeOnTop(bool),
    /// Toggles the section in the setting
    Section(Section, bool),
    Open(PathBuf),
    OpenInFileManager(PathBuf),
    /// The tree view's menu of the node at the path
    Tree(WorldTreePath, treeview::MenuItem),
}
impl MenuItem for Item {
    fn submenu(&self) -> Option<Vec<Self>> {
        let Self::Tree(path, item) = self else {
            return None;
        };
        let items = item.submenu()?;
        Some(
            items
                .into_iter()
                .map(|item| Self::Tree(path.clone(), item))
                .collect(),
        )
    }

    fn label(&self) -> String {
        match self {
            Self::Tree(_, item) => item.label(),
            Self::TreeOnTop(on) => format!("{} Tree on top", if *on { "✓" } else { " " }),
            Self::Section(section, shown) => {
                format!("{} {}", if *shown { "✓" } else { " " }, title(*section))
            }
            Self::Open(_) => "Open".to_string(),
            Self::OpenInFileManager(_) => "Open in file manager".to_string(),
        }
    }
}

const fn title(section: Section) -> &'static str {
    match section {
        Section::Tree => "Tree",
        Section::Folder => "Folder",
        Section::SubProjects => "Sub-projects",
        Section::ClaudeSessions => "Claude sessions",
        Section::Branches => "Branches",
    }
}

pub struct ProjectResponse {
    pub action: Option<ProjectAction>,
    /// The view used the event, so the applets shouldn't get it
    pub consumed: bool,
    pub damaged: bool,
}

/// The view's state, shared by the screens (it acts on the active one)
pub struct ProjectPointer {
    /// The view has the keyboard (the root's `SIDE_VIEW_KEYS`)
    pub keys: bool,
    list: TreeList<Row>,
    rows: Vec<TreeRow<Row>>,
    menu: Option<Menu<Item>>,
    /// The project shown, and what was read of it
    project: Option<ProjectId>,
    loaded: Option<Loaded>,
    files: Vec<file_tree::Entry>,
    expanded: HashSet<PathBuf>,
    view: ViewState,
    collapsed_projects: HashSet<ProjectId>,
    remotes_open: bool,
    /// Eg git's refusal to switch, until the next switch or project
    status: Option<String>,
    watcher: mpsc::Sender<ToWatcher>,
    /// The size last drawn at, for keys (`TreeList` scrolls by it)
    size: [f32; 2],
    /// The project's rows of the tree view (`set_tree`), and the focused one with its marker's color
    tree: Vec<TreeviewRow>,
    tree_focus: Option<(WorldTreePath, Color)>,
}

impl ProjectPointer {
    pub fn new(watcher: mpsc::Sender<ToWatcher>) -> Self {
        Self {
            keys: false,
            list: TreeList::new(false).draggable(),
            rows: Vec::new(),
            menu: None,
            project: None,
            loaded: None,
            files: Vec::new(),
            expanded: HashSet::new(),
            view: ViewState::default(),
            collapsed_projects: HashSet::new(),
            remotes_open: false,
            status: None,
            watcher,
            size: [0.0; 2],
            tree: Vec::new(),
            tree_focus: None,
        }
    }

    /// The project's rows of the tree view, and the focused one with its marker's color (each batch: the tree
    /// changes with focus, folds, titles)
    pub fn set_tree(&mut self, tree: Vec<TreeviewRow>, focus: Option<(WorldTreePath, Color)>) {
        self.tree = tree;
        self.tree_focus = focus;
        self.make_rows();
    }

    /// Shows this project (`None`: the view is hidden, nothing is read); whether it changed
    pub fn show(&mut self, project: Option<ProjectId>) -> bool {
        if project == self.project {
            return false;
        }
        self.project = project;
        let _ = self.watcher.send(ToWatcher::Watch(project));
        self.loaded = None;
        self.expanded.clear();
        self.collapsed_projects.clear();
        self.remotes_open = false;
        self.status = None;
        self.view = project
            .zip(project_link::store())
            .map_or_default(|(project, store)| store.load_view(project));
        self.rebuild();
        true
    }

    /// What the watcher read or did
    pub fn watched(&mut self, message: FromWatcher) {
        match message {
            FromWatcher::Loaded(loaded) if Some(loaded.project) == self.project => {
                self.loaded = Some(*loaded);
            }
            FromWatcher::Loaded(_) => return,
            FromWatcher::Switched(result) => self.status = result.err(),
        }
        self.rebuild();
    }

    /// The shown project's directory
    pub fn directory(&self) -> Option<&Path> {
        self.loaded.as_ref()?.meta.as_ref()?.directory.as_deref()
    }

    /// Reads its directory's files again and makes the rows
    fn rebuild(&mut self) {
        self.files.clear();
        if let Some(directory) = self.directory().map(Path::to_path_buf) {
            file_tree::push_entries(&directory, 0, &self.expanded, &mut self.files);
        }
        self.make_rows();
    }

    fn make_rows(&mut self) {
        let settings = settings::get();
        self.rows = self.loaded.as_ref().map_or_else(Vec::new, |loaded| {
            rows(
                loaded,
                &Shown {
                    tree_on_top: settings.project_view.tree_on_top,
                    sections: &settings.project_view.sections,
                    collapsed: &self.view.collapsed,
                    tree: &self.tree,
                    tree_focus: self.tree_focus.as_ref().map(|(path, color)| (path, *color)),
                    files: &self.files,
                    expanded: &self.expanded,
                    collapsed_projects: &self.collapsed_projects,
                    remotes_open: self.remotes_open,
                    status: self.status.as_deref(),
                    now: SystemTime::now(),
                },
                &settings.palette,
            )
        });
    }

    /// The setting changed (eg the sections)
    pub fn settings_changed(&mut self) {
        self.rebuild();
    }

    fn toggle_section(&mut self, section: Section) {
        let collapsed = &mut self.view.collapsed;
        match collapsed.iter().position(|&folded| folded == section) {
            Some(index) => {
                collapsed.remove(index);
            }
            None => collapsed.push(section),
        }
        if let (Some(project), Some(store)) = (self.project, project_link::store())
            && let Err(err) = store.save_view(project, &self.view)
        {
            log::warn!("Couldn't save the project view: {err}");
        }
        self.rebuild();
    }

    /// What opening (Enter, a click on the selected row) the row does
    fn open(&mut self, row: Row) -> Option<ProjectAction> {
        let project = self.project?;
        match row {
            Row::Header(section) => self.toggle_section(section),
            Row::Remotes => {
                self.remotes_open = !self.remotes_open;
                self.rebuild();
            }
            Row::File(path) if path.is_dir() => self.toggle_file(path),
            Row::File(path) => return Some(ProjectAction::OpenFile(path)),
            Row::SetDirectory(_) => return Some(ProjectAction::SetDirectory(project)),
            Row::SubProject(id) => return Some(ProjectAction::OpenProject(id)),
            Row::NewSubProject => return new_sub_project(project).map(ProjectAction::OpenProject),
            Row::NewSession => return Some(ProjectAction::Claude(None)),
            Row::Session(id) => {
                let session = self.session(&id)?;
                return Some(match session.live {
                    Some(live) => ProjectAction::FocusProcess(live.pid),
                    None => ProjectAction::Claude(Some(id)),
                });
            }
            Row::Branch(branch) => self.switch(branch),
            // its local name: git makes a branch tracking it
            Row::Remote(remote) => {
                let local = remote
                    .split_once('/')
                    .map_or(remote.as_str(), |(_, local)| local);
                self.switch(local.to_string());
            }
            Row::Node(path) => return Some(ProjectAction::Tree(TreeviewAction::Focus(path))),
            Row::Title | Row::Status | Row::Note(_) => {}
        }
        None
    }

    fn session(&self, id: &str) -> Option<&ClaudeSession> {
        self.loaded
            .as_ref()?
            .sessions
            .iter()
            .find(|session| session.id == id)
    }

    fn switch(&mut self, branch: String) {
        if let Some(directory) = self.directory() {
            let directory = directory.to_path_buf();
            let _ = self.watcher.send(ToWatcher::Switch { directory, branch });
        }
    }

    fn toggle_file(&mut self, path: PathBuf) {
        if !self.expanded.remove(&path) {
            self.expanded.insert(path);
        }
        self.rebuild();
    }

    /// Collapses or expands the row (`TreeAction::Toggle`, Left/Right); a node is folded in the tree itself
    fn toggle(&mut self, row: Row) -> Option<ProjectAction> {
        match row {
            Row::Node(path) => {
                return Some(ProjectAction::Tree(TreeviewAction::ToggleCollapsed(path)));
            }
            Row::Header(section) => self.toggle_section(section),
            Row::Remotes => {
                self.remotes_open = !self.remotes_open;
                self.rebuild();
            }
            Row::File(path) => self.toggle_file(path),
            Row::SubProject(id) => {
                if !self.collapsed_projects.remove(&id) {
                    self.collapsed_projects.insert(id);
                }
                self.rebuild();
            }
            _ => {}
        }
        None
    }

    fn list_action(&mut self, action: TreeAction<Row>) -> Option<ProjectAction> {
        match action {
            TreeAction::Ignored
            | TreeAction::Moved
            | TreeAction::DoubleClick(_)
            | TreeAction::Menu { .. } => None,
            TreeAction::Open(row) => self.open(row),
            TreeAction::Toggle(row) => self.toggle(row),
            TreeAction::Close(Row::Node(path)) => Some(ProjectAction::Tree(TreeviewAction::Node(
                path,
                NodeAction::Close,
            ))),
            TreeAction::DragStart(Row::Node(path)) => {
                Some(ProjectAction::Tree(TreeviewAction::StartDrag(path)))
            }
            TreeAction::Close(_) | TreeAction::DragStart(_) => None,
            // a node's pluck started: it's placed where dropped, else at the focus
            TreeAction::Drop {
                dragged: Row::Node(_),
                onto,
                zone,
            } => {
                let onto = match onto {
                    Some(Row::Node(path)) => self.tree.iter().find(|row| row.path == path),
                    _ => None,
                };
                Some(ProjectAction::Tree(TreeviewAction::Drop(
                    onto.map(|row| drop_target(row, zone)),
                )))
            }
            // sub-projects move like in the overview's list
            TreeAction::Drop {
                dragged,
                onto: Some(Row::SubProject(to)),
                zone,
            } => {
                let dropped = match dragged {
                    Row::SubProject(id) => project_link::move_project(id, to, zone),
                    Row::NewSubProject => project_link::create_at(to, zone, "Project").map(drop),
                    _ => return None,
                };
                if let Err(err) = dropped {
                    log::warn!("{err}");
                }
                None
            }
            TreeAction::Drop { .. } => None,
        }
    }

    /// A key while it has the keyboard: the list's (Up/Down, Left/Right, Enter)
    pub fn key(&mut self, symbol: KeySymbol) -> (Option<ProjectAction>, bool) {
        let area = area(self.size);
        let action = self.list.handle_key(&self.rows, symbol, &area);
        let damaged = action != TreeAction::Ignored;
        (self.list_action(action), damaged)
    }

    /// `event` is in the view's coords; `inside`: it's over the view
    pub fn handle_mouse(
        &mut self,
        event: &MouseEvent,
        inside: bool,
        size: [f32; 2],
    ) -> ProjectResponse {
        let response = |action, consumed, damaged| ProjectResponse {
            action,
            consumed,
            damaged,
        };
        if let Some(menu) = &mut self.menu {
            match menu.handle_mouse(event, size) {
                None => {}
                Some(MenuEvent::Stay { damaged }) => return response(None, inside, damaged),
                Some(MenuEvent::Close(item)) => {
                    self.menu = None;
                    let action = item.and_then(Self::menu_item);
                    return response(action, true, true);
                }
            }
        }
        let area = area(size);
        let pressed = self.list.is_pressed();
        let mut event = *event;
        if !inside {
            // no hover outside; a release there ends a press (a drag drops on no row)
            event.position = [-1.0; 2];
            if matches!(event.kind, MouseEventKind::Scroll { .. }) {
                event.kind = MouseEventKind::Motion;
            }
        }
        let action = self.list.handle_mouse(&self.rows, &event, &area);
        let damaged = action != TreeAction::Ignored;
        if let TreeAction::Menu { row, position } = &action {
            self.menu = Some(Menu::new(self.menu_items(row.as_ref()), *position));
        }
        response(self.list_action(action), inside || pressed, damaged)
    }

    /// A right click's menu on `row`: a node's the tree view's, a file's how to open it; else (eg empty space) the
    /// sections to show
    fn menu_items(&self, row: Option<&Row>) -> Vec<Item> {
        match row {
            Some(Row::File(path)) if !path.is_dir() => {
                vec![
                    Item::Open(path.clone()),
                    Item::OpenInFileManager(path.clone()),
                ]
            }
            Some(Row::Node(path)) => {
                let closable = self
                    .tree
                    .iter()
                    .any(|row| &row.path == path && row.closable());
                node_items(closable, false)
                    .into_iter()
                    .map(|item| Item::Tree(path.clone(), item))
                    .collect()
            }
            _ => {
                let settings = settings::get();
                let shown = &settings.project_view.sections;
                std::iter::once(Item::TreeOnTop(settings.project_view.tree_on_top))
                    .chain(
                        Section::ALL
                            .into_iter()
                            .map(|section| Item::Section(section, shown.contains(&section))),
                    )
                    .collect()
            }
        }
    }

    fn menu_item(item: Item) -> Option<ProjectAction> {
        match item {
            Item::TreeOnTop(on) => {
                if let Err(err) =
                    sonamu_script::set_setting("project_view.tree_on_top", (!on).into())
                {
                    log::warn!("Couldn't set project_view.tree_on_top: {err}");
                }
                None
            }
            Item::Section(section, shown) => {
                let sections: Vec<serde_json::Value> = settings::get()
                    .project_view
                    .sections
                    .iter()
                    .copied()
                    .filter(|&other| other != section)
                    .chain((!shown).then_some(section))
                    .map(|section| section.name().into())
                    .collect();
                if let Err(err) =
                    sonamu_script::set_setting("project_view.sections", sections.into())
                {
                    log::warn!("Couldn't set project_view.sections: {err}");
                }
                None
            }
            Item::Tree(path, treeview::MenuItem::Action(action)) => {
                Some(ProjectAction::Tree(TreeviewAction::Node(path, action)))
            }
            Item::Tree(path, treeview::MenuItem::ViewRoot) => {
                Some(ProjectAction::Tree(TreeviewAction::SetViewRoot(path)))
            }
            Item::Tree(..) => None,
            Item::Open(path) => Some(ProjectAction::OpenFile(path)),
            Item::OpenInFileManager(path) => Some(ProjectAction::OpenInFileManager(path)),
        }
    }

    /// The rows and its menu in a `[width, height]` box
    pub fn view(&mut self, settings: &Settings, size: [f32; 2]) -> UITree {
        self.size = size;
        let mut children = self.list.draw(&self.rows, &area(size), self.keys);
        if self.rows.is_empty() {
            children.push(Rows::new(0.0).row(
                0,
                size[0],
                None,
                vec![Rows::new(0.0).text(
                    ui::text("Loading…", settings.palette.inactive),
                    ui::PAD,
                    size[0],
                )],
            ));
        }
        children.extend(self.menu.as_ref().map(|menu| menu.render(size)));
        UITree::new_styled(
            UIElement::Backgrounded(ui::panel_bg(&settings.palette)),
            Style::full_size(),
            children,
        )
    }
}

const fn area([width, height]: [f32; 2]) -> TreeArea {
    TreeArea {
        left: 0.0,
        top: 0.0,
        width,
        height,
    }
}

/// A sub-project of `parent` named "Project", like the overview's `+ new sub-project`
fn new_sub_project(parent: ProjectId) -> Option<ProjectId> {
    let store = project_link::store()?;
    let meta = crate::project_store::ProjectMeta {
        name: "Project".to_string(),
        ..Default::default()
    };
    store
        .create(&mut store.load_tree(), parent, &meta)
        .inspect_err(|err| log::warn!("Couldn't make a sub-project: {err}"))
        .ok()
}

/// What the rows show besides what was read
struct Shown<'a> {
    tree_on_top: bool,
    sections: &'a [Section],
    tree: &'a [TreeviewRow],
    tree_focus: Option<(&'a WorldTreePath, Color)>,
    collapsed: &'a [Section],
    files: &'a [file_tree::Entry],
    expanded: &'a HashSet<PathBuf>,
    collapsed_projects: &'a HashSet<ProjectId>,
    remotes_open: bool,
    status: Option<&'a str>,
    now: SystemTime,
}

fn note(section: Section, text: &str, palette: &Palette) -> TreeRow<Row> {
    TreeRow {
        color: Some(palette.inactive),
        ..TreeRow::new(Row::Note(section), 1, text)
    }
}

/// The title, then each shown section's header and (unless collapsed) its rows, one level in
fn rows(loaded: &Loaded, shown: &Shown, palette: &Palette) -> Vec<TreeRow<Row>> {
    let meta = loaded.meta.as_ref();
    let icon = meta
        .and_then(|meta| meta.icon.clone())
        .unwrap_or_else(|| super::node_tree::GROUP_ICON.to_string());
    let name = meta.map_or_else(|| loaded.project.to_string(), |meta| meta.name.clone());
    // the project node's own row is the title, its tree under it
    let mut rows = if shown.tree_on_top && !shown.tree.is_empty() {
        tree_rows(shown, 0)
    } else {
        vec![TreeRow {
            color: Some(meta.and_then(|meta| meta.color).unwrap_or(palette.accent)),
            ..TreeRow::new(Row::Title, 0, format!("{icon}  {name}"))
        }]
    };
    if let Some(status) = shown.status {
        rows.push(TreeRow {
            color: Some(settings::ERROR),
            ..TreeRow::new(Row::Status, 0, status)
        });
    }
    let directory = meta.and_then(|meta| meta.directory.as_ref());
    for &section in shown.sections {
        let collapsed = shown.collapsed.contains(&section);
        rows.push(TreeRow {
            expander: Some(collapsed),
            color: Some(palette.inactive),
            ..TreeRow::new(Row::Header(section), 0, title(section))
        });
        if collapsed {
            continue;
        }
        if directory.is_none() && !matches!(section, Section::SubProjects | Section::Tree) {
            rows.push(TreeRow {
                color: Some(palette.inactive),
                ..TreeRow::new(Row::SetDirectory(section), 1, NO_DIRECTORY)
            });
            continue;
        }
        match section {
            Section::Tree => {
                if shown.tree.is_empty() {
                    rows.push(note(section, "empty", palette));
                }
                rows.extend(tree_rows(shown, 1));
            }
            Section::Folder => {
                if shown.files.is_empty() {
                    rows.push(note(section, "empty", palette));
                }
                rows.extend(shown.files.iter().map(|entry| {
                    file_tree::row(
                        entry,
                        Row::File(entry.path.clone()),
                        1,
                        shown.expanded,
                        palette.fg,
                    )
                }));
            }
            Section::SubProjects => match &loaded.tree {
                Some(tree) => rows.extend(
                    sub_project_rows(tree, &loaded.metas, shown.collapsed_projects)
                        .into_iter()
                        .map(|row| {
                            let id = match row.id {
                                SubRow::New => Row::NewSubProject,
                                SubRow::Project(id) => Row::SubProject(id),
                            };
                            TreeRow {
                                depth: row.depth + 1,
                                ..row.with_id(id)
                            }
                        }),
                ),
                None => rows.push(note(section, "no project store", palette)),
            },
            Section::ClaudeSessions => {
                rows.push(TreeRow {
                    color: Some(palette.inactive),
                    ..TreeRow::new(Row::NewSession, 1, "+ new session")
                });
                rows.extend(
                    loaded
                        .sessions
                        .iter()
                        .map(|session| session_row(session, shown.now, palette)),
                );
            }
            Section::Branches => match &loaded.git {
                Ok(git) => rows.extend(branch_rows(git, shown.remotes_open, palette)),
                Err(err) => rows.push(note(section, err, palette)),
            },
        }
    }
    rows
}

/// The project's tree rows (its node's, then what's under it), `indent` levels in
fn tree_rows(shown: &Shown, indent: usize) -> Vec<TreeRow<Row>> {
    treeview::list_rows(shown.tree, shown.tree_focus)
        .into_iter()
        .zip(shown.tree)
        .map(|(row, node)| TreeRow {
            depth: row.depth + indent,
            ..row.with_id(Row::Node(node.path.clone()))
        })
        .collect()
}

fn session_row(session: &ClaudeSession, now: SystemTime, palette: &Palette) -> TreeRow<Row> {
    let age = now
        .duration_since(session.modified)
        .map_or_else(|_| "now".to_string(), |age| short_age(age.as_secs()));
    // before its title, which a narrow column cuts
    let (lead, color) = match session.live {
        Some(live) if live.busy => ("● ", palette.accent),
        Some(_) => ("● ", palette.fg),
        None => ("", palette.fg),
    };
    TreeRow {
        lead: lead.to_string(),
        color: Some(color),
        ..TreeRow::new(
            Row::Session(session.id.clone()),
            1,
            format!("{age} · {}", ui::one_line(&session.title)),
        )
    }
}

/// Eg `5m`, `3h`, `2d`
fn short_age(seconds: u64) -> String {
    match seconds {
        0..60 => "now".to_string(),
        60..3600 => format!("{}m", seconds / 60),
        3600..86400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86400),
    }
}

fn branch_rows(git: &Git, remotes_open: bool, palette: &Palette) -> Vec<TreeRow<Row>> {
    let mut rows: Vec<TreeRow<Row>> = git
        .branches
        .iter()
        .map(|branch| {
            let count = |arrow: char, count: u32| {
                if count > 0 {
                    format!(" {arrow}{count}")
                } else {
                    String::new()
                }
            };
            let tracking = count('↑', branch.ahead) + &count('↓', branch.behind);
            TreeRow {
                color: Some(if branch.current {
                    palette.accent
                } else {
                    palette.fg
                }),
                mark: branch.current.then(|| ("●".to_string(), palette.accent)),
                ..TreeRow::new(
                    Row::Branch(branch.name.clone()),
                    1,
                    format!("{}{tracking}", branch.name),
                )
            }
        })
        .collect();
    if !git.remotes.is_empty() {
        rows.push(TreeRow {
            color: Some(palette.inactive),
            expander: Some(!remotes_open),
            ..TreeRow::new(Row::Remotes, 1, "remotes")
        });
        if remotes_open {
            rows.extend(
                git.remotes
                    .iter()
                    .map(|remote| TreeRow::new(Row::Remote(remote.clone()), 2, remote.clone())),
            );
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{nodular_applet::project_watch::Branch, project_store::ProjectMeta};

    fn loaded(directory: Option<&str>) -> Loaded {
        Loaded {
            project: ProjectId::ROOT,
            meta: Some(ProjectMeta {
                name: "P".into(),
                directory: directory.map(PathBuf::from),
                ..ProjectMeta::default()
            }),
            tree: Some(crate::project_store::ProjectTree::default()),
            metas: std::collections::HashMap::default(),
            sessions: Vec::new(),
            git: Ok(Git {
                branches: vec![Branch {
                    name: "dev".into(),
                    current: true,
                    ahead: 1,
                    behind: 0,
                }],
                remotes: vec!["origin/dev".into()],
            }),
        }
    }

    fn ids(
        loaded: &Loaded,
        sections: &[Section],
        collapsed: &[Section],
        remotes_open: bool,
    ) -> Vec<Row> {
        let shown = Shown {
            tree_on_top: false,
            sections,
            tree: &[],
            tree_focus: None,
            collapsed,
            files: &[],
            expanded: &HashSet::new(),
            collapsed_projects: &HashSet::new(),
            remotes_open,
            status: None,
            now: SystemTime::now(),
        };
        rows(loaded, &shown, &Palette::default())
            .into_iter()
            .map(|row| row.id)
            .collect()
    }

    #[test]
    fn sections_show_in_the_settings_order_and_collapse() {
        let loaded = loaded(Some("/p"));
        assert_eq!(
            ids(
                &loaded,
                &[Section::Branches, Section::SubProjects],
                &[Section::SubProjects],
                false
            ),
            [
                Row::Title,
                Row::Header(Section::Branches),
                Row::Branch("dev".into()),
                Row::Remotes,
                Row::Header(Section::SubProjects),
            ]
        );
        assert!(
            ids(&loaded, &[Section::Branches], &[], true)
                .contains(&Row::Remote("origin/dev".into()))
        );
    }

    #[test]
    fn without_a_directory_its_sections_ask_for_one() {
        let loaded = loaded(None);
        assert_eq!(
            ids(
                &loaded,
                &[Section::Folder, Section::SubProjects],
                &[],
                false
            ),
            [
                Row::Title,
                Row::Header(Section::Folder),
                Row::SetDirectory(Section::Folder),
                Row::Header(Section::SubProjects),
                Row::NewSubProject,
            ]
        );
    }

    /// The tree's rows are nodes one level in, the focused one marked; they open (focus) on a click
    #[test]
    fn the_tree_section_shows_the_projects_nodes() {
        let path = |index| {
            WorldTreePath(vec![sonamu_common::utils::tree::world_tree::Step::Child(
                index,
            )])
        };
        let tree = vec![
            TreeviewRow::for_test(path(0), 0, false),
            TreeviewRow::for_test(path(1), 0, true),
        ];
        let focused = path(1);
        let shown = Shown {
            tree_on_top: false,
            sections: &[Section::Tree],
            collapsed: &[],
            tree: &tree,
            tree_focus: Some((&focused, Color::WHITE)),
            files: &[],
            expanded: &HashSet::new(),
            collapsed_projects: &HashSet::new(),
            remotes_open: false,
            status: None,
            now: SystemTime::now(),
        };
        let rows = rows(&loaded(None), &shown, &Palette::default());
        let nodes: Vec<_> = rows
            .iter()
            .filter(|row| matches!(row.id, Row::Node(_)))
            .collect();
        assert_eq!(nodes.len(), 2);
        assert!(
            nodes
                .iter()
                .all(|row| row.depth == 1 && row.clicks && row.closable)
        );
        assert_eq!(nodes[1].marker, Some(Color::WHITE));
        assert!(nodes[1].underline);
    }

    /// With `tree_on_top`, the project node's row is the title, its tree under it, the sections after
    #[test]
    fn the_tree_can_be_on_top() {
        let path = |steps: &[usize]| {
            WorldTreePath(
                steps
                    .iter()
                    .map(|&index| sonamu_common::utils::tree::world_tree::Step::Child(index))
                    .collect(),
            )
        };
        let tree = vec![
            TreeviewRow::for_test(path(&[0]), 0, true),
            TreeviewRow::for_test(path(&[0, 0]), 1, false),
        ];
        let shown = Shown {
            tree_on_top: true,
            sections: &[Section::SubProjects],
            collapsed: &[],
            tree: &tree,
            tree_focus: None,
            files: &[],
            expanded: &HashSet::new(),
            collapsed_projects: &HashSet::new(),
            remotes_open: false,
            status: None,
            now: SystemTime::now(),
        };
        let ids: Vec<_> = rows(&loaded(None), &shown, &Palette::default())
            .into_iter()
            .map(|row| (row.id, row.depth))
            .collect();
        assert_eq!(
            ids,
            [
                (Row::Node(path(&[0])), 0),
                (Row::Node(path(&[0, 0])), 1),
                (Row::Header(Section::SubProjects), 0),
                (Row::NewSubProject, 1),
            ]
        );
    }

    #[test]
    fn ages_are_short() {
        assert_eq!(short_age(30), "now");
        assert_eq!(short_age(5 * 60), "5m");
        assert_eq!(short_age(3 * 3600 + 5), "3h");
        assert_eq!(short_age(2 * 86400), "2d");
    }
}
