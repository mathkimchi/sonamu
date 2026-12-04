//! The project manager (#112, Super+P): the stored projects' tree, like a file explorer. Enter turns its tab into a
//! link to the selected project (or goes to the link that has it open); it also makes, renames and deletes them.

use crate::{
    nodular_applet::{
        AppletContext, AppletSpawner, AppletSpawnerTrait, NodeRequest, NodularAppletInitializer,
        StandardApplet, node_tree::GROUP_ICON, project_link,
    },
    project_store::{ProjectId, ProjectMeta, ProjectStore, ProjectTree},
    standard_keybinds::handle_standard_keybinds,
    ui::{self, PAD, Rows, fields::Edit, fields::TextInput, row_height},
};
use sonamu_common::{
    command,
    sap::{packets::StandardEvent, session::SavedApplet},
    settings,
    utils::tree::world_tree::WorldTree,
};
use sonamu_ui::{
    color::Color,
    display_units::DisplayContainerSize,
    ui_element::{UIElement, UITree},
    ui_event::{KeyModifiers, KeySymbol, MouseEvent, MouseEventKind, UIEvent},
};
use std::collections::HashMap;

/// Its spawner's name; also the keybind command opening it
pub const SPAWNER: &str = "projects";
const LABEL: &str = "Projects";
/// Evdev's Delete (`KeySymbol` has none)
const KEY_DELETE: u32 = 111;
const HINT: &str = "Enter open · Ctrl+N new · Ctrl+R rename · Delete";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    /// Makes a project named after the filter, under the root, and opens it
    New,
    Project {
        id: ProjectId,
        depth: usize,
    },
}

pub struct ProjectManagerApplet {
    hook: AppletContext,
    store: Option<ProjectStore>,
    tree: ProjectTree,
    metas: HashMap<ProjectId, ProjectMeta>,
    /// New projects go under it (eg the project it was opened in), unless under the selected one (Ctrl+N)
    parent: ProjectId,
    /// Typed text: shows the projects whose name has it (and their parents)
    filter: TextInput,
    rows: Vec<Row>,
    selected: usize,
    scroll: usize,
    scrolled: ui::ScrollSteps,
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
                selected: 0,
                scroll: 0,
                scrolled: ui::ScrollSteps::default(),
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
        let selected = self.selected_project();
        self.rows = vec![Row::New];
        self.push_rows(&self.tree.children.clone(), 0, &filter);
        self.selected = selected
            .and_then(|id| self.rows.iter().position(|row| *row == self.row_of(id)))
            .unwrap_or_else(|| usize::from(!filter.is_empty() && self.rows.len() > 1));
        self.follow_selection();
    }

    /// The projects at `depth` with a match in their subtree
    fn push_rows(&mut self, projects: &[ProjectTree], depth: usize, filter: &str) -> bool {
        let mut any = false;
        for project in projects {
            let index = self.rows.len();
            self.rows.push(Row::Project {
                id: project.id,
                depth,
            });
            let matches = self.metas[&project.id].name.to_lowercase().contains(filter);
            if self.push_rows(&project.children, depth + 1, filter) || matches {
                any = true;
            } else {
                self.rows.truncate(index);
            }
        }
        any
    }

    fn row_of(&self, id: ProjectId) -> Row {
        self.rows
            .iter()
            .copied()
            .find(|row| matches!(row, Row::Project { id: row_id, .. } if *row_id == id))
            .unwrap_or(Row::New)
    }

    fn selected_project(&self) -> Option<ProjectId> {
        match self.rows.get(self.selected)? {
            Row::Project { id, .. } => Some(*id),
            Row::New => None,
        }
    }

    fn list(&self) -> Rows {
        Rows::new(row_height()).scrolled(self.scroll)
    }

    fn shown(&self) -> usize {
        self.list().fitting(self.size.height as f32 - row_height())
    }

    fn follow_selection(&mut self) {
        let shown = self.shown();
        self.scroll = ui::scroll_to(self.scroll, self.selected, shown)
            .min(ui::max_scroll(self.rows.len(), shown));
    }

    /// Turns its tab into a link to the project, or goes to the link that has it open
    fn open(&mut self, id: ProjectId) {
        match project_link::loaded(id) {
            Some(Some(uid)) => {
                command::send(uid, "focus", Vec::new());
                self.hook.request(NodeRequest::Close);
            }
            Some(None) => self.message = Some("It's still opening".to_string()),
            None => match project_link::link(id) {
                Some(link) => self.hook.request(NodeRequest::Replace(link)),
                None => self.message = Some("Couldn't open it".to_string()),
            },
        }
    }

    /// A new project under `parent`, named after the filter
    fn create(&mut self, parent: ProjectId) -> Option<ProjectId> {
        let store = self.store.as_ref()?;
        let name = match self.filter.text.trim() {
            "" => "Project",
            name => name,
        };
        let meta = ProjectMeta {
            name: name.to_string(),
            ..ProjectMeta::default()
        };
        match store.create(&mut self.tree, parent, &meta) {
            Ok(id) => {
                self.metas.insert(id, meta);
                Some(id)
            }
            Err(err) => {
                self.message = Some(format!("Couldn't make it: {err}"));
                None
            }
        }
    }

    /// Whether it or (`with_children`) a sub-project is open, which renaming or deleting it here would undo
    fn open_in(&self, id: ProjectId, with_children: bool) -> bool {
        let mut ids = vec![id];
        if with_children {
            ids.extend(subtree(&self.tree, id).map_or_else(Vec::new, ProjectTree::descendants));
        }
        ids.into_iter().any(|id| project_link::loaded(id).is_some())
    }

    fn rename(&mut self, id: ProjectId, name: String) {
        let Some(store) = &self.store else {
            return;
        };
        let meta = ProjectMeta {
            name,
            ..store.load_meta(id).unwrap_or_default()
        };
        match store.save_meta(id, &meta) {
            Ok(()) => {
                self.metas.insert(id, meta);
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
        if let Err(err) = store.trash(&mut self.tree, id, with_children) {
            self.message = Some(format!("Couldn't delete it: {err}"));
        }
        self.reload();
    }

    fn handle_key(&mut self, key: KeySymbol, modifiers: KeyModifiers, raw_keycode: u32) {
        let deleting = self.deleting.take();
        self.message = None;
        if let Some(renaming) = &mut self.renaming {
            match renaming.handle_key(key, modifiers) {
                Edit::Commit => {
                    let name = self.renaming.take().unwrap().text;
                    if let (Some(id), false) = (self.selected_project(), name.trim().is_empty()) {
                        self.rename(id, name.trim().to_string());
                    }
                }
                Edit::Cancel => self.renaming = None,
                Edit::Changed | Edit::Ignored => {}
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
            KeySymbol::ArrowKeyUp | KeySymbol::ArrowKeyDown => {
                let down = matches!(key, KeySymbol::ArrowKeyDown);
                self.selected = ui::step(Some(self.selected), down, self.rows.len()).unwrap_or(0);
            }
            KeySymbol::PageUp | KeySymbol::PageDown => {
                let page = ui::page(self.shown());
                self.selected = if matches!(key, KeySymbol::PageDown) {
                    (self.selected + page).min(self.rows.len().saturating_sub(1))
                } else {
                    self.selected.saturating_sub(page)
                };
            }
            KeySymbol::Enter => match selected {
                Some(id) => self.open(id),
                None => {
                    if let Some(id) = self.create(self.parent) {
                        self.open(id);
                    }
                }
            },
            KeySymbol::Escape if self.filter.text.is_empty() => {
                self.hook.request(NodeRequest::Close);
            }
            KeySymbol::Char('n') if modifiers.ctrl => {
                if let Some(id) = self.create(selected.unwrap_or(self.parent)) {
                    self.filter = TextInput::new(String::new());
                    self.update_rows();
                    self.selected = self
                        .rows
                        .iter()
                        .position(|row| *row == self.row_of(id))
                        .unwrap_or(0);
                    self.renaming = Some(TextInput::new(self.metas[&id].name.clone()));
                }
            }
            KeySymbol::Char('r') if modifiers.ctrl => match selected {
                Some(id) if self.open_in(id, false) => {
                    self.message = Some("It's open: rename it in its overview (r)".to_string());
                }
                Some(id) => self.renaming = Some(TextInput::new(self.metas[&id].name.clone())),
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
        self.follow_selection();
    }

    fn handle_mouse(&mut self, event: MouseEvent) {
        let list = self.list();
        match event.kind {
            MouseEventKind::Button {
                button: ui::BTN_LEFT,
                pressed: true,
            } => {
                let Some(index) = list
                    .row_at(event.position[1])
                    .filter(|&index| index < self.rows.len())
                else {
                    return;
                };
                // a click on the selected row opens it
                if index == self.selected && self.renaming.is_none() {
                    self.handle_key(KeySymbol::Enter, KeyModifiers::NONE, 0);
                } else {
                    self.selected = index;
                    self.renaming = None;
                }
            }
            MouseEventKind::Scroll { delta, v120, .. } => {
                let steps = self.scrolled.add(delta, v120) as isize;
                let max = ui::max_scroll(self.rows.len(), self.shown());
                self.scroll = self.scroll.saturating_add_signed(steps).min(max);
            }
            _ => {}
        }
    }

    /// Its indent, text and (a project's) color
    fn row_label(&self, row: Row) -> (f32, String, Option<Color>) {
        match row {
            Row::New if self.filter.text.trim().is_empty() => {
                (0.0, "+ New project".to_string(), None)
            }
            Row::New => (
                0.0,
                format!("+ New project \u{201c}{}\u{201d}", self.filter.text.trim()),
                None,
            ),
            Row::Project { id, depth } => {
                let meta = &self.metas[&id];
                let icon = meta.icon.clone().unwrap_or_else(|| GROUP_ICON.to_string());
                let open = if project_link::loaded(id).is_some() {
                    "  \u{25cf}"
                } else {
                    ""
                };
                let label = format!("{icon} {}{open}", meta.name);
                (depth as f32 * ui::INDENT, label, meta.color)
            }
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
            UIEvent::WindowResized(size) => {
                self.size = size;
                self.follow_selection();
            }
            UIEvent::Key {
                symbol: Some(key),
                modifiers,
                raw_keycode,
                pressed: true,
            } => self.handle_key(key, modifiers, raw_keycode),
            UIEvent::Mouse(event) => self.handle_mouse(event),
            _ => return,
        }
        self.hook.damage_window();
    }

    fn get_window_standard_applet(&self, size: DisplayContainerSize) -> UITree {
        let palette = settings::get().palette;
        let width = size.width as f32;
        let header = Rows::with_height(0.0, row_height());
        let filter = if self.filter.text.is_empty() && self.renaming.is_none() {
            ui::text("Type to filter", palette.inactive)
        } else {
            self.filter.element(self.renaming.is_none(), &palette)
        };
        let note = self.message.as_deref().unwrap_or(HINT);
        let mut children = vec![header.row(
            0,
            width,
            Some(ui::raised_bg(&palette)),
            vec![
                header.text(filter, PAD, width / 3.0),
                header.text(ui::text(note, palette.inactive), width / 3.0, width - PAD),
            ],
        )];
        let list = self.list();
        let shown = self.shown();
        for (index, &row) in self.rows.iter().enumerate().skip(self.scroll).take(shown) {
            let selected = index == self.selected;
            let (indent, label, color) = self.row_label(row);
            let label = match &self.renaming {
                Some(renaming) if selected => renaming.element(true, &palette),
                _ => ui::text(label, color.map_or(palette.fg, ui::with_opacity)),
            };
            children.push(list.row(
                index,
                width,
                selected.then(|| ui::selected_bg(&palette)),
                vec![list.text(label, PAD + indent, width - PAD)],
            ));
        }
        children.extend(ui::scrollbar(
            &palette,
            ui::scrollbar_x(width),
            [row_height(), size.height as f32 - row_height()],
            self.scroll,
            shown,
            self.rows.len(),
        ));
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
