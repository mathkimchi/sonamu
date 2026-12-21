//! The root's treeview: an outline of the tree that can be clicked (focus) and dragged (pluck and place).
//!
//! Rows are placed at a fixed height, so the root can hit-test them itself.

use super::node_tree::{INACTIVE_MARK, without_icon};
use crate::{
    icons,
    ui::menu::MenuEvent,
    ui::{
        self, BTN_RIGHT, Rows, row_height,
        tree_list::{DropZone, TreeAction, TreeArea, TreeList, TreeRow},
        with_opacity,
    },
};
use sonamu_common::sap::packets::AppIcon;
use sonamu_common::{
    sap::packets::{NewApplet, NodeAction, SpawnPosition},
    settings,
    utils::tree::{
        tree_node_path::TraversableTree,
        world_tree::{Step, WorldTree, WorldTreePath},
    },
};

use sonamu_ui::{
    color::Color,
    ui_element::{Style, UIElement, UITree},
    ui_event::{MouseEvent, MouseEventKind},
};

pub(super) const TOP_PAD: f32 = 8.0;
/// What the menu's `New` items list, and their labels
const NEW_APPLETS: [(NewApplet, &str); 5] = [
    (NewApplet::Projects, "Project selector"),
    (NewApplet::Terminal, "Terminal"),
    (NewApplet::Browser, "Browser"),
    (NewApplet::FileManager, "File manager"),
    (NewApplet::Group, "Group"),
];

pub struct TreeviewRow {
    pub path: WorldTreePath,
    pub(crate) depth: usize,
    label: String,
    /// Its text's color (`Treeview::colors`), else the palette's
    pub color: Option<Color>,
    /// A link to a stored project (`Treeview::links`, #112): underlined
    pub link: bool,
    /// Drawn in place of its Nerd Font icon (`Treeview::app_icons`)
    pub app_icon: Option<AppIcon>,
    /// Has a close button (shown while hovered): not the root, nor a `‹` row
    closable: bool,
    /// The `‹` row: the view root's parent
    up: bool,
}

impl TreeviewRow {
    #[cfg(test)]
    pub(crate) fn for_test(path: WorldTreePath, depth: usize, link: bool) -> Self {
        Self {
            path,
            depth,
            label: String::new(),
            color: None,
            link,
            app_icon: None,
            closable: true,
            up: false,
        }
    }

    /// Has a close button: not a root, nor the `‹` row
    pub const fn closable(&self) -> bool {
        self.closable
    }
}

/// One row per node of the tree, and per element of each applet's inner tree, in DFS order.
///
/// `treeview` is the view root's subtree and `base` its path, so rows get paths from the real root.
/// `up` is the view root's parent (path and label): a dim first row, to widen the view by focusing it.
pub fn treeview_rows(
    treeview: &WorldTree<String>,
    base: &WorldTreePath,
    up: Option<(WorldTreePath, String)>,
) -> Vec<TreeviewRow> {
    let mut rows = Vec::new();
    push_rows(treeview, &WorldTreePath::root(), 0, false, &mut rows);
    for row in &mut rows {
        row.path.0.splice(0..0, base.0.iter().copied());
    }
    if let Some((path, label)) = up {
        rows.insert(
            0,
            TreeviewRow {
                path,
                depth: 0,
                label: format!("‹ {label}"),
                color: None,
                link: false,
                app_icon: None,
                closable: false,
                up: true,
            },
        );
    }
    rows
}

/// `skip_root`: the world's root is already the row above (`prefix`; an applet's inner tree root is the applet itself).
fn push_rows(
    world: &WorldTree<String>,
    prefix: &WorldTreePath,
    depth: usize,
    skip_root: bool,
    rows: &mut Vec<TreeviewRow>,
) {
    let WorldTree::World(root) = world else {
        return;
    };
    for path in root.iter_paths_dfs() {
        if skip_root && path.is_root() {
            continue;
        }
        let value = &root[&path];
        let row_depth = depth + path.depth();
        let closable = !(prefix.0.is_empty() && path.is_root());
        let mut full_path = prefix.clone();
        if skip_root {
            full_path.push_inner(&WorldTreePath::from_tree_path(&path));
        } else {
            full_path.0.extend(WorldTreePath::from_tree_path(&path).0);
        }
        rows.push(TreeviewRow {
            path: full_path.clone(),
            depth: row_depth,
            label: value.get_root_value().clone(),
            color: None,
            link: false,
            app_icon: None,
            closable,
            up: false,
        });
        push_rows(value, &full_path, row_depth, true, rows);
    }
}

/// The row showing the focus: its own row, or if that is hidden (inside a collapsed node), the row it is hidden in
pub(crate) fn focused_row(rows: &[TreeviewRow], focus_path: &WorldTreePath) -> WorldTreePath {
    if rows.iter().any(|row| &row.path == focus_path) {
        return focus_path.clone();
    }
    rows.iter()
        .filter(|row| focus_path.starts_with(&row.path))
        .max_by_key(|row| row.path.0.len())
        .map_or_else(|| focus_path.clone(), |row| row.path.clone())
}

/// Mouse state over the treeview: its list (rows of `TreeviewRow`s, then the `+` row, `None`) clicks, drags,
/// closes and right clicks them (`ui::tree_list`); it maps those to the tree
pub struct TreeviewPointer {
    /// Draws the rows (and the `+` row, `None`), scrolls them, and selects the focused one (its keys are traversal's)
    list: TreeList<Option<WorldTreePath>>,
    /// The `+` row is hovered, pinned at the bottom or in the list
    plus_hovered: bool,
    /// The focused row last scrolled to, so it is scrolled to again only when focus moves
    followed: Option<WorldTreePath>,
    /// Opened by a right click
    menu: Option<Menu<WorldTreePath>>,
}
impl Default for TreeviewPointer {
    fn default() -> Self {
        Self {
            list: TreeList::new(true).draggable().double_clicks(),
            plus_hovered: false,
            followed: None,
            menu: None,
        }
    }
}

/// A right-click menu: actions on a node (a row's path, or a zoom-out view pane's node), or what can be added
pub(super) struct Menu<T> {
    /// Where its actions go
    pub target: T,
    pub list: ui::menu::Menu<MenuItem>,
}

/// The items of a node's menu; `view_root` adds "Set as view root"
pub(super) fn node_items(closable: bool, view_root: bool) -> Vec<MenuItem> {
    let mut items = vec![MenuItem::New { sibling: false }];
    if closable {
        items.push(MenuItem::New { sibling: true });
    }
    items.push(MenuItem::Action(NodeAction::MakeGroup));
    if view_root {
        items.push(MenuItem::ViewRoot);
    }
    if closable {
        items.extend(
            [
                NodeAction::Deactivate,
                NodeAction::Close,
                NodeAction::CloseWithChildren,
            ]
            .map(MenuItem::Action),
        );
    }
    items
}

impl<T> Menu<T> {
    pub(super) const fn new(target: T, items: Vec<MenuItem>, position: [f32; 2]) -> Self {
        Self {
            target,
            list: ui::menu::Menu::new(items, position),
        }
    }

    /// `event` is relative to where it is drawn, at `size`; `None` if the event isn't the menu's
    pub(super) fn handle_mouse(
        &mut self,
        event: &MouseEvent,
        size: [f32; 2],
    ) -> Option<MenuEvent<MenuItem>> {
        self.list.handle_mouse(event, size)
    }

    pub(super) fn render(&self, size: [f32; 2]) -> UITree {
        self.list.render(size)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum MenuItem {
    /// Lists what can be added, as a child or as the next sibling
    New {
        sibling: bool,
    },
    Action(NodeAction),
    /// Shows the tree the row is in
    ViewRoot,
}
impl ui::menu::MenuItem for MenuItem {
    fn submenu(&self) -> Option<Vec<Self>> {
        match *self {
            Self::New { sibling } => Some(new_items(sibling)),
            _ => None,
        }
    }

    fn label(&self) -> String {
        match *self {
            Self::New { sibling: false } => "New child ›",
            Self::New { sibling: true } => "New sibling below ›",
            Self::Action(NodeAction::Close) => "Close",
            Self::Action(NodeAction::CloseWithChildren) => "Close with children",
            Self::Action(NodeAction::Deactivate) => "Deactivate",
            Self::Action(NodeAction::MakeGroup) => "Make group",
            Self::ViewRoot => "Set as view root",
            Self::Action(NodeAction::Spawn { applet, .. }) => NEW_APPLETS
                .iter()
                .find(|(new, _)| *new == applet)
                .map_or("?", |(_, label)| label),
        }
        .to_string()
    }
}

/// What can be added, as a child or as the next sibling
fn new_items(sibling: bool) -> Vec<MenuItem> {
    NEW_APPLETS
        .iter()
        .map(|&(applet, _)| MenuItem::Action(NodeAction::Spawn { applet, sibling }))
        .collect()
}

/// Where a drop on `row` goes: the path of the parent, and the position among its children.
/// Roots (incl. inner roots) and `‹` rows have no siblings, so they are appended to.
/// An applet that can't insert there (eg one without a `NodeTree`) appends or gives it back.
pub(super) fn drop_target(row: &TreeviewRow, zone: DropZone) -> (WorldTreePath, SpawnPosition) {
    let append = || (row.path.clone(), SpawnPosition::AppendChild);
    let Some((&last, parent)) = row.path.0.split_last().filter(|_| row.closable) else {
        return append();
    };
    let (Step::Child(index) | Step::Inner(index)) = last;
    let child_index = match zone {
        DropZone::Middle => return append(),
        DropZone::Top => index,
        DropZone::Bottom => index + 1,
    };
    let position = match last {
        Step::Child(_) => SpawnPosition::InsertChild { child_index },
        Step::Inner(_) => SpawnPosition::InsertInner { child_index },
    };
    (WorldTreePath(parent.to_vec()), position)
}

pub enum TreeviewAction {
    Focus(WorldTreePath),
    /// Its `▾`/`▸` was clicked
    ToggleCollapsed(WorldTreePath),
    /// Pluck at this path
    StartDrag(WorldTreePath),
    /// Place at this path, or at the focus if dropped outside the treeview
    Drop(Option<(WorldTreePath, SpawnPosition)>),
    /// Do this to the node at this path (eg its close button was clicked)
    Node(WorldTreePath, NodeAction),
    /// Show the tree the node at this path is in
    SetViewRoot(WorldTreePath),
}

pub struct TreeviewResponse {
    pub action: Option<TreeviewAction>,
    /// The treeview used the event, so the applets shouldn't get it
    pub consumed: bool,
    /// The treeview looks different now
    pub damaged: bool,
}

impl TreeviewPointer {
    /// A press that started on a row hasn't been released yet, or its menu is open
    pub const fn is_pressed(&self) -> bool {
        self.list.is_pressed() || self.menu.is_some()
    }

    /// The open menu's part of `handle_mouse`; `None` if the event is the rows'
    fn handle_menu_mouse(
        &mut self,
        event: &MouseEvent,
        in_treeview: bool,
        size: [f32; 2],
    ) -> Option<TreeviewResponse> {
        let menu = self.menu.as_mut()?;
        let action = match menu.handle_mouse(event, size)? {
            MenuEvent::Stay { damaged } => {
                return Some(TreeviewResponse {
                    action: None,
                    consumed: in_treeview,
                    damaged,
                });
            }
            MenuEvent::Close(Some(MenuItem::Action(action))) => {
                Some(TreeviewAction::Node(menu.target.clone(), action))
            }
            MenuEvent::Close(Some(MenuItem::ViewRoot)) => {
                Some(TreeviewAction::SetViewRoot(menu.target.clone()))
            }
            MenuEvent::Close(_) => None,
        };
        self.menu = None;
        Some(TreeviewResponse {
            action,
            consumed: in_treeview,
            damaged: true,
        })
    }

    /// Opens the menu at `position`: a node row's actions, else (empty space, `‹`, `+`) what can be added at
    /// `general`
    fn open_menu(
        &mut self,
        row: Option<&TreeviewRow>,
        general: &WorldTreePath,
        position: [f32; 2],
    ) {
        let (target, items) = match row.filter(|row| !row.up) {
            Some(row) => (row.path.clone(), node_items(row.closable, true)),
            None => (general.clone(), new_items(false)),
        };
        self.menu = Some(Menu::new(target, items, position));
    }

    /// `position` is relative to the treeview's top-left; `in_treeview` is whether it's over the treeview.
    /// `general` is where the menu of the empty space (or a `‹` or `+` row) and the `+` row add things.
    pub fn handle_mouse(
        &mut self,
        event: &MouseEvent,
        in_treeview: bool,
        rows: &[TreeviewRow],
        general: &WorldTreePath,
        size: [f32; 2],
    ) -> TreeviewResponse {
        if let Some(response) = self.handle_menu_mouse(event, in_treeview, size) {
            return response;
        }
        let (area, pinned) = list_area(rows.len(), size);
        let mut list_rows = list_rows(rows, None);
        if pinned.is_none() {
            list_rows.push(plus_row(false));
        }
        let pressed = self.list.is_pressed();
        let on_pinned_plus =
            in_treeview && pinned.is_some_and(|plus| event.position[1] >= f64::from(plus.top));
        // outside, or on the pinned `+` row: on no row of the list (and no scrolling it)
        let list_event = if in_treeview && !on_pinned_plus {
            *event
        } else {
            MouseEvent {
                kind: match event.kind {
                    MouseEventKind::Scroll { .. } => MouseEventKind::Motion,
                    kind => kind,
                },
                position: [-1.0; 2],
                ..*event
            }
        };
        let list_action = self.list.handle_mouse(&list_rows, &list_event, &area);
        let plus_hovered = !self.list.is_pressed()
            && (on_pinned_plus
                || (pinned.is_none() && in_treeview && self.list.hovered() == Some(rows.len())));
        let mut damaged = std::mem::replace(&mut self.plus_hovered, plus_hovered) != plus_hovered;
        damaged |= list_action != TreeAction::Ignored;
        let row_of = |path: &WorldTreePath| rows.iter().find(|row| &row.path == path);
        let add = || {
            TreeviewAction::Node(
                general.clone(),
                NodeAction::Spawn {
                    applet: NewApplet::Projects,
                    sibling: false,
                },
            )
        };
        let action = match list_action {
            TreeAction::Ignored | TreeAction::Moved => None,
            TreeAction::Open(Some(path)) => Some(TreeviewAction::Focus(path)),
            TreeAction::DoubleClick(Some(path)) => Some(TreeviewAction::SetViewRoot(path)),
            TreeAction::Open(None) | TreeAction::DoubleClick(None) => Some(add()),
            TreeAction::Toggle(path) => path.map(TreeviewAction::ToggleCollapsed),
            TreeAction::Close(path) => {
                path.map(|path| TreeviewAction::Node(path, NodeAction::Close))
            }
            TreeAction::DragStart(path) => path.map(TreeviewAction::StartDrag),
            TreeAction::Drop { onto, zone, .. } => Some(TreeviewAction::Drop(match onto {
                Some(Some(path)) => row_of(&path).map(|row| drop_target(row, zone)),
                Some(None) => Some((general.clone(), SpawnPosition::AppendChild)),
                None => on_pinned_plus.then(|| (general.clone(), SpawnPosition::AppendChild)),
            })),
            TreeAction::Menu { row, position } => {
                self.open_menu(row.flatten().as_ref().and_then(row_of), general, position);
                None
            }
        };
        // the pinned `+` row, out of the list
        let action = match event.kind {
            MouseEventKind::Button {
                button,
                pressed: true,
            } if on_pinned_plus && !pressed => {
                if button == BTN_RIGHT {
                    self.open_menu(None, general, event.position.map(|coord| coord as f32));
                    damaged = true;
                    None
                } else {
                    Some(add())
                }
            }
            _ => action,
        };
        TreeviewResponse {
            damaged,
            action,
            consumed: in_treeview || pressed,
        }
    }

    /// Scrolls to the focused row if focus moved there since the last render
    pub fn render(
        &mut self,
        rows: &[TreeviewRow],
        [width, height]: [f32; 2],
        focus_path: &WorldTreePath,
        focus_inner: bool,
    ) -> UITree {
        let settings = settings::get();
        let focused_row = focused_row(rows, focus_path);
        let marker = if focus_inner {
            settings.border.focused
        } else {
            settings.palette.accent
        };
        let mut list_rows = list_rows(rows, Some((&focused_row, marker)));
        let (area, pinned) = list_area(rows.len(), [width, height]);
        if pinned.is_none() {
            list_rows.push(plus_row(self.plus_hovered));
        }
        if self.followed.as_ref() != Some(&focused_row) {
            self.list
                .set_selected(Some(Some(focused_row.clone())), &list_rows, &area);
            self.followed = Some(focused_row.clone());
        }
        let layout = self.list.layout(list_rows.len(), &area);
        let mut children = self.list.draw(&list_rows, &area, true);
        let shown = layout.scroll
            ..list_rows
                .len()
                .min(layout.scroll + layout.fitting(area.top + area.height));
        let left = (width - ui::text_width("+")) / 2.0;
        let plus = ui::text("+", with_opacity(settings.palette.fg));
        match pinned {
            Some(pinned) => children.push(
                pinned
                    .row(
                        0,
                        width,
                        Some(plus_bg(self.plus_hovered)),
                        vec![pinned.text(plus, left, width)],
                    )
                    .with_pointer(),
            ),
            None if shown.contains(&rows.len()) => children.push(UITree::new_styled(
                UIElement::Nothing,
                layout.style(rows.len(), 0.0, width),
                vec![Rows::new(0.0).text(plus, left, width)],
            )),
            None => {}
        }
        if let Some(menu) = &self.menu {
            children.push(menu.render([width, height]));
        }
        UITree::new_styled(
            UIElement::Backgrounded(ui::panel_bg(&settings.palette)),
            Style::full_size(),
            children,
        )
    }
}

/// Where `count` rows are in a treeview `[width, height]`. The `+` row is the list's last, unless they don't all fit
/// with it: then it is pinned at the bottom, out of the list (`Some`, its place as row 0).
fn list_area(count: usize, [width, height]: [f32; 2]) -> (TreeArea, Option<Rows>) {
    let full = TreeArea {
        left: 0.0,
        top: TOP_PAD,
        width,
        height: height - TOP_PAD,
    };
    if count < Rows::new(TOP_PAD).fitting(height) {
        return (full, None);
    }
    let plus_top = height - row_height();
    let area = TreeArea {
        height: plus_top - TOP_PAD,
        ..full
    };
    (area, Some(Rows::new(plus_top)))
}

/// The rows as the list draws them: `▾`/`▸` as expanders, inactive ones dim with their mark not underlined, links
/// underlined, the `focused` one marked in its color; a click focuses one, a double click sets the view root;
/// nodes (not roots, nor `‹`) are closable and take drops beside them
pub(super) fn list_rows(
    rows: &[TreeviewRow],
    focused: Option<(&WorldTreePath, Color)>,
) -> Vec<TreeRow<Option<WorldTreePath>>> {
    rows.iter()
        .map(|row| {
            let (expander, label) = match row.label.strip_prefix('▾') {
                Some(label) => (Some(false), label),
                None => match row.label.strip_prefix('▸') {
                    Some(label) => (Some(true), label),
                    None => (None, row.label.as_str()),
                },
            };
            let label = label.strip_prefix(' ').unwrap_or(label);
            let (lead, label) = match label.strip_prefix(INACTIVE_MARK) {
                Some(label) => (INACTIVE_MARK.to_string(), label),
                None => (String::new(), label),
            };
            let icon = (row.app_icon.as_ref()).and_then(|icon| icons::apps().get_icon(icon));
            let label = match icon {
                Some(_) => without_icon(label),
                None => label,
            };
            TreeRow {
                lead,
                icon,
                color: row.color,
                expander,
                dim: is_inactive(row),
                underline: row.link,
                clicks: true,
                closable: row.closable,
                drops_beside: row.closable,
                marker: focused
                    .filter(|(path, _)| **path == row.path)
                    .map(|(_, color)| color),
                ..TreeRow::new(
                    Some(row.path.clone()),
                    row.depth,
                    if label.is_empty() { "…" } else { label },
                )
            }
        })
        .collect()
}

/// The `+` row as the list's last (its `+` drawn centered over it): a click adds a project selector, a right click
/// lists what else can be added
fn plus_row(hovered: bool) -> TreeRow<Option<WorldTreePath>> {
    TreeRow {
        background: Some(plus_bg(hovered)),
        clicks: true,
        drops_beside: false,
        ..TreeRow::new(None, 0, "")
    }
}

fn plus_bg(hovered: bool) -> Color {
    let palette = &settings::get().palette;
    if hovered {
        ui::guide(palette)
    } else {
        ui::raised_bg(palette)
    }
}

/// Its node is inactive (see `INACTIVE_MARK`)
fn is_inactive(row: &TreeviewRow) -> bool {
    row.label
        .trim_start_matches(['▾', '▸', ' '])
        .starts_with(INACTIVE_MARK.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::BTN_LEFT;

    /// A top-level node's row
    fn row(index: usize) -> TreeviewRow {
        TreeviewRow {
            path: WorldTreePath(vec![Step::Child(index)]),
            depth: 0,
            label: format!("row {index}"),
            color: None,
            link: false,
            app_icon: None,
            closable: true,
            up: false,
        }
    }

    fn mouse(position: [f64; 2], kind: MouseEventKind) -> MouseEvent {
        MouseEvent {
            position,
            kind,
            time_msec: None,
        }
    }

    /// Dragging a node to a row below the shown ones: the wheel still scrolls
    #[test]
    fn scrolls_while_dragging() {
        let rows: Vec<_> = (0..30).map(row).collect();
        let size = [200.0, TOP_PAD + 5.0 * row_height()];
        let mut pointer = TreeviewPointer::default();
        let general = WorldTreePath::root();
        let send = |pointer: &mut TreeviewPointer, event| {
            pointer.handle_mouse(&event, true, &rows, &general, size);
        };
        let on_row = [20.0, f64::from(TOP_PAD + row_height() / 2.0)];
        let press = MouseEventKind::Button {
            button: BTN_LEFT,
            pressed: true,
        };
        send(&mut pointer, mouse(on_row, press));
        send(
            &mut pointer,
            mouse([20.0, on_row[1] + 40.0], MouseEventKind::Motion),
        );
        assert!(pointer.list.dragged().is_some());
        let wheel = MouseEventKind::Scroll {
            delta: [0.0, 0.0],
            v120: Some([0, 120]),
            stop: [false; 2],
            ctrl: false,
            logo: false,
        };
        send(&mut pointer, mouse(on_row, wheel));
        let (area, _) = list_area(rows.len(), size);
        assert_eq!(pointer.list.layout(rows.len(), &area).scroll, 1);
    }

    /// The `+` row after the last one: a click adds a project selector at `general`, a right click lists the rest
    #[test]
    fn plus_row_adds() {
        let rows = vec![row(0)];
        let size = [200.0, TOP_PAD + 5.0 * row_height()];
        let general = WorldTreePath(vec![Step::Child(3)]);
        let on_plus = [20.0, f64::from(TOP_PAD + 1.5 * row_height())];
        let mut pointer = TreeviewPointer::default();
        let press = |button| MouseEventKind::Button {
            button,
            pressed: true,
        };
        pointer.handle_mouse(
            &mouse(on_plus, press(BTN_LEFT)),
            true,
            &rows,
            &general,
            size,
        );
        let release = MouseEventKind::Button {
            button: BTN_LEFT,
            pressed: false,
        };
        let response = pointer.handle_mouse(&mouse(on_plus, release), true, &rows, &general, size);
        assert!(matches!(
            response.action,
            Some(TreeviewAction::Node(path, NodeAction::Spawn { applet: NewApplet::Projects, sibling: false }))
                if path == general
        ));
        pointer.handle_mouse(
            &mouse(on_plus, press(BTN_RIGHT)),
            true,
            &rows,
            &general,
            size,
        );
        let menu = pointer.menu.as_ref().expect("a menu");
        assert_eq!(menu.target, general);
        assert_eq!(menu.list.items.len(), NEW_APPLETS.len());
    }

    /// More rows than fit: the `+` row is pinned at the bottom, still adding, however far the rows are scrolled
    #[test]
    fn plus_row_pinned() {
        let rows: Vec<_> = (0..30).map(row).collect();
        let size = [200.0, TOP_PAD + 5.0 * row_height()];
        let general = WorldTreePath::root();
        let on_plus = [20.0, f64::from(size[1] - row_height() / 2.0)];
        let mut pointer = TreeviewPointer::default();
        let press = MouseEventKind::Button {
            button: BTN_LEFT,
            pressed: true,
        };
        let response = pointer.handle_mouse(&mouse(on_plus, press), true, &rows, &general, size);
        assert!(matches!(
            response.action,
            Some(TreeviewAction::Node(_, NodeAction::Spawn { .. }))
        ));
        let above = [20.0, on_plus[1] - f64::from(row_height())];
        pointer.handle_mouse(&mouse(above, press), true, &rows, &general, size);
        assert_eq!(pointer.list.pressed(), Some(&Some(rows[3].path.clone())));
    }

    /// Rows that don't all fit: the part of a row left above the pinned `+` row shows none, so a press there
    /// takes none
    #[test]
    fn part_of_a_row_is_no_row() {
        let rows: Vec<_> = (0..30).map(row).collect();
        let size = [200.0, TOP_PAD + 5.5 * row_height()];
        let general = WorldTreePath::root();
        let mut pointer = TreeviewPointer::default();
        let press = MouseEventKind::Button {
            button: BTN_LEFT,
            pressed: true,
        };
        // 4 rows fit above the `+` row; the 5th would start here
        let below = [20.0, f64::from(TOP_PAD + 4.25 * row_height())];
        pointer.handle_mouse(&mouse(below, press), true, &rows, &general, size);
        assert!(!pointer.list.is_pressed());
        let last = [20.0, f64::from(TOP_PAD + 3.5 * row_height())];
        pointer.handle_mouse(&mouse(last, press), true, &rows, &general, size);
        assert_eq!(pointer.list.pressed(), Some(&Some(rows[3].path.clone())));
    }

    /// A node whose name starts like the `‹` row gets a node's menu, the `‹` row the empty space's
    #[test]
    fn menu_tells_the_up_row_by_its_kind() {
        let rows = vec![
            TreeviewRow {
                label: "‹ parent".to_string(),
                closable: false,
                up: true,
                ..row(0)
            },
            TreeviewRow {
                label: "‹ named like it".to_string(),
                ..row(1)
            },
        ];
        let size = [200.0, TOP_PAD + 5.0 * row_height()];
        let general = WorldTreePath::root();
        let right = MouseEventKind::Button {
            button: BTN_RIGHT,
            pressed: true,
        };
        let on = |row: f32| [20.0, f64::from(TOP_PAD + (row + 0.5) * row_height())];
        let mut pointer = TreeviewPointer::default();
        pointer.handle_mouse(&mouse(on(1.0), right), true, &rows, &general, size);
        let menu = pointer.menu.take().expect("a menu");
        assert_eq!(menu.target, rows[1].path);
        assert_eq!(menu.list.items.len(), node_items(true, true).len());
        pointer.handle_mouse(&mouse(on(0.0), right), true, &rows, &general, size);
        assert_eq!(pointer.menu.expect("a menu").target, general);
    }

    /// Hovering the `+` row, and leaving it for the empty space below or outside the treeview, redraws
    #[test]
    fn plus_row_hover_redraws() {
        let rows = vec![row(0)];
        let size = [200.0, TOP_PAD + 5.0 * row_height()];
        let general = WorldTreePath::root();
        let mut pointer = TreeviewPointer::default();
        let mut move_to = |row: f32, inside: bool| {
            let at = [20.0, f64::from(TOP_PAD + (row + 0.5) * row_height())];
            let event = mouse(at, MouseEventKind::Motion);
            pointer
                .handle_mouse(&event, inside, &rows, &general, size)
                .damaged
        };
        assert!(move_to(1.0, true), "onto +");
        assert!(!move_to(1.0, true), "still on +");
        assert!(move_to(3.0, true), "below +");
        assert!(move_to(1.0, true), "back onto +");
        assert!(move_to(1.0, false), "out of the treeview");
    }
}
