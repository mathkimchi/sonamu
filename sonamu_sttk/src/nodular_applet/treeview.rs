//! The root's treeview: an outline of the tree that can be clicked (focus) and dragged (pluck and place).
//!
//! Rows are placed at a fixed height, so the root can hit-test them itself.

use super::node_tree::{INACTIVE_MARK, without_generic_icon};
use crate::{
    icons,
    ui::{
        self, BTN_LEFT, BTN_RIGHT, INDENT, PAD, Rows, rect, row_height,
        tree_list::{self, DropZone, TreeArea, TreeList, TreeRow},
        with_opacity,
    },
};
use sonamu_common::{
    sap::packets::{NewApplet, NodeAction, SpawnPosition},
    settings::{self, Settings},
    utils::tree::{
        tree_node_path::TraversableTree,
        world_tree::{Step, WorldTree, WorldTreePath},
    },
};
use std::time::Instant;

use sonamu_ui::{
    color::Color,
    ui_element::{Style, UIElement, UITree, font_size},
    ui_event::{MouseEvent, MouseEventKind},
};

pub(super) const TOP_PAD: f32 = 8.0;
const MARKER_WIDTH: f32 = 6.0;
/// The clickable width of a row's `▾`/`▸`, from the start of its label
fn triangle_width() -> f32 {
    font_size()
}
/// The width of a row's close button, at its right end
pub fn close_width() -> f32 {
    row_height()
}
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
    /// A wl client's app id, whose icon is drawn in place of its generic one (`Treeview::app_icons`, #181)
    pub app_icon: Option<String>,
    /// Has a close button (shown while hovered): not the root, nor a `‹` row
    closable: bool,
    /// The `‹` row: the view root's parent
    up: bool,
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

/// Mouse state over the treeview
#[derive(Default)]
pub struct TreeviewPointer {
    hovered: Option<usize>,
    /// The pointer is on the hovered row's close button
    hovered_close: bool,
    /// Where in the hovered row the pointer is
    zone: DropZone,
    press: Option<Press>,
    /// Draws the rows (and the `+` row, `None`), scrolls them, and selects the focused one (its keys are traversal's)
    list: TreeList<Option<WorldTreePath>>,
    /// The focused row last scrolled to, so it is scrolled to again only when focus moves
    followed: Option<WorldTreePath>,
    /// Opened by a right click
    menu: Option<Menu<WorldTreePath>>,
    /// The last click on a row's name, to tell a double click
    last_click: Option<(WorldTreePath, Instant)>,
}

/// A right-click menu: actions on a node (a row's path, or a zoom-out view pane's node), or what can be added
pub(super) struct Menu<T> {
    /// Where its actions go
    pub target: T,
    /// Where it was opened; it is moved to fit (`rect`)
    position: [f32; 2],
    items: Vec<MenuItem>,
    hovered: Option<usize>,
}

/// What a mouse event did to an open menu (`Menu::handle_mouse`)
pub(super) enum MenuEvent {
    Stay {
        damaged: bool,
    },
    /// It closes, with the item chosen if any
    Close(Option<MenuItem>),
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
            position,
            items,
            hovered: None,
        }
    }

    /// `event` is relative to where it is drawn, at `size`; `None` if the event isn't the menu's
    pub(super) fn handle_mouse(&mut self, event: &MouseEvent, size: [f32; 2]) -> Option<MenuEvent> {
        let item = self.item_at(event.position, size);
        Some(match event.kind {
            MouseEventKind::Motion => MenuEvent::Stay {
                damaged: std::mem::replace(&mut self.hovered, item) != item,
            },
            MouseEventKind::Button {
                button: BTN_LEFT,
                pressed: true,
            } => match item.map(|index| self.items[index]) {
                Some(MenuItem::New { sibling }) => {
                    self.items = new_items(sibling);
                    self.hovered = None;
                    MenuEvent::Stay { damaged: true }
                }
                // a click elsewhere closes it
                item => MenuEvent::Close(item),
            },
            MouseEventKind::Button {
                button: BTN_LEFT,
                pressed: false,
            } => MenuEvent::Stay { damaged: false },
            MouseEventKind::Button { pressed: true, .. } => MenuEvent::Close(None),
            MouseEventKind::Button { .. } | MouseEventKind::Scroll { .. } => return None,
        })
    }

    /// `[x, y, width, height]` in a treeview of this size, moved left and up to fit
    fn rect(&self, [width, height]: [f32; 2]) -> [f32; 4] {
        let menu_width = (font_size() * 12.0).min(width);
        let menu_height = self.items.len() as f32 * row_height();
        let [x, y] = self.position;
        [
            x.min(width - menu_width).max(0.0),
            y.min(height - menu_height).max(0.0),
            menu_width,
            menu_height,
        ]
    }

    fn item_at(&self, [x, y]: [f64; 2], size: [f32; 2]) -> Option<usize> {
        let [left, top, width, height] = self.rect(size).map(f64::from);
        ((left..left + width).contains(&x) && (top..top + height).contains(&y))
            .then(|| Rows::new(0.0).row_at(y - top))
            .flatten()
    }

    pub(super) fn render(&self, size: [f32; 2]) -> UITree {
        let [x, y, width, height] = self.rect(size);
        let text = with_opacity(settings::get().palette.fg);
        let rows = Rows::new(0.0);
        let items = self
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let background = (self.hovered == Some(index))
                    .then_some(ui::raised_bg(&settings::get().palette));
                let label = rows.text(ui::text(item.label(), text), ui::POPUP_PAD, width);
                rows.row(index, width, background, vec![label])
                    .with_pointer()
            })
            .collect();
        UITree::new_styled(
            UIElement::Backgrounded(ui::popup_bg(&settings::get().palette)),
            Style::absolute([x, y], [width, height]),
            vec![ui::frame(
                ui::guide(&settings::get().palette),
                0.0,
                1.0,
                Style::full_size(),
                items,
            )],
        )
    }
}

#[derive(Clone, Copy)]
pub(super) enum MenuItem {
    /// Lists what can be added, as a child or as the next sibling
    New {
        sibling: bool,
    },
    Action(NodeAction),
    /// Shows the tree the row is in
    ViewRoot,
}
impl MenuItem {
    fn label(self) -> String {
        match self {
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
fn drop_target(row: &TreeviewRow, zone: DropZone) -> (WorldTreePath, SpawnPosition) {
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

struct Press {
    path: WorldTreePath,
    position: [f64; 2],
    dragging: bool,
    /// On the row's `▾`/`▸` (a click collapses or expands it instead of focusing it)
    on_triangle: bool,
    /// On the row's close button, so a click closes it
    on_close: bool,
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
        self.press.is_some() || self.menu.is_some()
    }

    /// The menu's part of `handle_mouse`; `None` if the event is the rows'
    fn handle_menu_mouse(
        &mut self,
        event: &MouseEvent,
        in_treeview: bool,
        row: Option<&TreeviewRow>,
        general: &WorldTreePath,
        size: [f32; 2],
    ) -> Option<TreeviewResponse> {
        let response = |action, damaged| {
            Some(TreeviewResponse {
                action,
                consumed: in_treeview,
                damaged,
            })
        };
        if let MouseEventKind::Button {
            button: BTN_RIGHT,
            pressed: true,
        } = event.kind
            && in_treeview
            && self.press.is_none()
        {
            let position = event.position.map(|coord| coord as f32);
            let (target, items) = match row.filter(|row| !row.up) {
                Some(row) => (row.path.clone(), node_items(row.closable, true)),
                None => (general.clone(), new_items(false)),
            };
            self.menu = Some(Menu::new(target, items, position));
            return response(None, true);
        }
        let menu = self.menu.as_mut()?;
        let action = match menu.handle_mouse(event, size)? {
            MenuEvent::Stay { damaged } => return response(None, damaged),
            MenuEvent::Close(Some(MenuItem::Action(action))) => {
                Some(TreeviewAction::Node(menu.target.clone(), action))
            }
            MenuEvent::Close(Some(MenuItem::ViewRoot)) => {
                Some(TreeviewAction::SetViewRoot(menu.target.clone()))
            }
            MenuEvent::Close(_) => None,
        };
        self.menu = None;
        response(action, true)
    }

    /// A click: pressed and released on the same row
    fn click_action(&mut self, press: &Press, row: Option<&TreeviewRow>) -> Option<TreeviewAction> {
        let last_click = self.last_click.take();
        row.filter(|row| row.path == press.path).map(|row| {
            let target = row.path.clone();
            let double = last_click
                .is_some_and(|(path, time)| path == target && time.elapsed() < ui::double_click());
            if !press.on_close && !press.on_triangle && !double {
                self.last_click = Some((target.clone(), Instant::now()));
            }
            if press.on_close {
                TreeviewAction::Node(target, NodeAction::Close)
            } else if press.on_triangle {
                TreeviewAction::ToggleCollapsed(target)
            } else if double {
                TreeviewAction::SetViewRoot(target)
            } else {
                TreeviewAction::Focus(target)
            }
        })
    }

    /// The list's hover and scrolling; no hover while dragging: the drop marker shows where
    fn list_hover(
        &mut self,
        event: &MouseEvent,
        in_treeview: bool,
        rows: &[TreeviewRow],
        area: &TreeArea,
        plus_listed: bool,
    ) {
        if matches!(event.kind, MouseEventKind::Button { .. }) {
            return;
        }
        let dragging = self.press.as_ref().is_some_and(|press| press.dragging);
        let mut list_rows = list_rows(rows, None, None);
        if plus_listed {
            list_rows.push(plus_row(false));
        }
        let away = MouseEvent {
            kind: MouseEventKind::Motion,
            position: [-1.0; 2],
            ..*event
        };
        let scroll = matches!(event.kind, MouseEventKind::Scroll { .. });
        if in_treeview && (scroll || !dragging) {
            self.list.handle_mouse(&list_rows, event, area);
        }
        if !in_treeview || dragging {
            self.list.handle_mouse(&list_rows, &away, area);
        }
    }

    /// `position` is relative to the treeview's top-left; `in_treeview` is whether it's over the treeview.
    /// `general` is where the menu of the empty space (or a `‹` or `+` row) and the `+` row add things.
    pub fn handle_mouse(
        &mut self,
        event: &MouseEvent,
        in_treeview: bool,
        rows: &[TreeviewRow],
        general: &WorldTreePath,
        [width, height]: [f32; 2],
    ) -> TreeviewResponse {
        let [x, y] = event.position;
        let (area, pinned) = list_area(rows.len(), [width, height]);
        // before the rows are hit: a scroll moves them
        self.list_hover(event, in_treeview, rows, &area, pinned.is_none());
        let layout = self
            .list
            .layout(rows.len() + usize::from(pinned.is_none()), &area);
        let index = in_treeview
            .then(|| row_at(&layout, &area, pinned, rows.len(), y))
            .flatten();
        let row = index.filter(|&index| index < rows.len());
        let on_add = index == Some(rows.len());

        let within = layout.within(y);
        let zone = row.map_or(DropZone::Middle, |_| DropZone::at(within));
        if let Some(response) = self.handle_menu_mouse(
            event,
            in_treeview,
            row.map(|index| &rows[index]),
            general,
            [width, height],
        ) {
            return response;
        }
        let on_close =
            row.is_some_and(|index| rows[index].closable && x >= f64::from(width - close_width()));
        // the `+` row's too, which draws its own hover
        let hovered = index.filter(|&index| index <= rows.len());
        let mut damaged = std::mem::replace(&mut self.hovered, hovered) != hovered;
        damaged |= std::mem::replace(&mut self.hovered_close, on_close) != on_close;
        damaged |= std::mem::replace(&mut self.zone, zone) != zone;
        let mut action = None;
        let consumed = in_treeview || self.press.is_some();

        match event.kind {
            MouseEventKind::Motion => {
                if let Some(press) = &mut self.press
                    && !press.dragging
                    && ui::dragged(press.position, event.position)
                {
                    press.dragging = true;
                    action = Some(TreeviewAction::StartDrag(press.path.clone()));
                    damaged = true;
                }
            }
            MouseEventKind::Button {
                button: BTN_LEFT,
                pressed: true,
            } if on_add && self.press.is_none() => {
                action = Some(TreeviewAction::Node(
                    general.clone(),
                    NodeAction::Spawn {
                        applet: NewApplet::Projects,
                        sibling: false,
                    },
                ));
            }
            MouseEventKind::Button {
                button: BTN_LEFT,
                pressed: true,
            } => {
                if let Some(index) = row {
                    let row = &rows[index];
                    let text_left = f64::from(PAD + row.depth as f32 * INDENT);
                    self.press = Some(Press {
                        path: row.path.clone(),
                        position: event.position,
                        dragging: false,
                        on_triangle: has_triangle(row)
                            && (text_left..text_left + f64::from(triangle_width()))
                                .contains(&event.position[0]),
                        on_close,
                    });
                }
            }
            MouseEventKind::Button {
                button: BTN_LEFT,
                pressed: false,
            } => {
                if let Some(press) = self.press.take() {
                    action = if press.dragging {
                        Some(TreeviewAction::Drop(
                            row.map(|index| drop_target(&rows[index], zone))
                                .or_else(|| {
                                    on_add.then(|| (general.clone(), SpawnPosition::AppendChild))
                                }),
                        ))
                    } else {
                        self.click_action(&press, row.map(|index| &rows[index]))
                    };
                    damaged = true;
                }
            }
            // scrolled by the list
            MouseEventKind::Scroll { .. } => damaged |= in_treeview,
            MouseEventKind::Button { .. } => {}
        }

        TreeviewResponse {
            action,
            consumed,
            damaged,
        }
    }

    /// The `×` that closes a hovered row, in `layout`'s row
    fn close_button(&self, width: f32, settings: &Settings, layout: &Rows) -> UITree {
        let color = if self.hovered_close {
            settings.palette.fg
        } else {
            settings.palette.inactive
        };
        let left = width - close_width() + (close_width() - font_size()) / 2.0;
        layout
            .text(
                ui::text("×", with_opacity(color)),
                left,
                left + close_width(),
            )
            .with_pointer()
    }

    /// Where a drag over the row drops: a line between siblings, else a border around the row (into it)
    fn drop_marker(&self, row: &TreeviewRow, width: f32) -> UITree {
        let zone = match drop_target(row, self.zone).1 {
            SpawnPosition::AppendChild => DropZone::Middle,
            _ => self.zone,
        };
        tree_list::drop_marker(row.depth, zone, width)
    }

    /// What the treeview adds over row `index` (drawn by the list): focus marker, close button, drop marker, the
    /// clickable `▾`/`▸`
    fn row_extras(
        &self,
        index: usize,
        row: &TreeviewRow,
        focused_row: &WorldTreePath,
        focus_inner: bool,
        width: f32,
        layout: &Rows,
    ) -> Option<UITree> {
        let settings = settings::get();
        let dragging = self.press.as_ref().filter(|press| press.dragging);
        let is_hovered = self.hovered == Some(index);
        let is_dragged = dragging.is_some_and(|press| press.path == row.path);
        let mut parts = Vec::new();
        if row.path == *focused_row {
            let marker = if focus_inner {
                settings.border.focused
            } else {
                settings.palette.accent
            };
            parts.push(rect(
                with_opacity(marker),
                [0.0, 0.0],
                [MARKER_WIDTH, row_height()],
            ));
        }
        // like a browser tab's, only on the hovered row
        if row.closable && is_hovered && dragging.is_none() {
            parts.push(self.close_button(width, &settings, &Rows::new(0.0)));
        }
        if has_triangle(row) {
            let text_left = PAD + row.depth as f32 * INDENT;
            parts.push(
                UITree::leaf_styled(
                    UIElement::Nothing,
                    Style::absolute([text_left, 0.0], [triangle_width(), row_height()]),
                )
                .with_pointer(),
            );
        }
        if dragging.is_some() && is_hovered && !is_dragged {
            parts.push(self.drop_marker(row, width));
        }
        (!parts.is_empty())
            .then(|| UITree::new_styled(UIElement::Nothing, layout.style(index, 0.0, width), parts))
    }

    /// Scrolls to the focused row if focus moved there since the last render
    pub fn render(
        &mut self,
        rows: &[TreeviewRow],
        [width, height]: [f32; 2],
        focus_path: &WorldTreePath,
        focus_inner: bool,
    ) -> UITree {
        let focused_row = focused_row(rows, focus_path);
        let dragged = self
            .press
            .as_ref()
            .filter(|press| press.dragging)
            .map(|press| press.path.clone());
        let closing = self
            .hovered
            .filter(|&index| dragged.is_none() && rows.get(index).is_some_and(|row| row.closable));
        let plus_hovered = dragged.is_none() && self.hovered == Some(rows.len());
        let mut list_rows = list_rows(rows, dragged.as_ref(), closing);
        let (area, pinned) = list_area(rows.len(), [width, height]);
        if pinned.is_none() {
            list_rows.push(plus_row(plus_hovered));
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
        let plus = ui::text("+", with_opacity(settings::get().palette.fg));
        match pinned {
            Some(pinned) => children.push(
                pinned
                    .row(
                        0,
                        width,
                        Some(plus_bg(plus_hovered)),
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
        children.extend(
            shown
                .filter(|&index| index < rows.len())
                .filter_map(|index| {
                    self.row_extras(
                        index,
                        &rows[index],
                        &focused_row,
                        focus_inner,
                        width,
                        &layout,
                    )
                }),
        );
        if let Some(menu) = &self.menu {
            children.push(menu.render([width, height]));
        }
        UITree::new_styled(
            UIElement::Backgrounded(ui::panel_bg(&settings::get().palette)),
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

/// The index of the row (`count`: the `+` row's, `pinned` or not) at `y`, from the list's `layout` in `area`
fn row_at(
    layout: &Rows,
    area: &TreeArea,
    pinned: Option<Rows>,
    count: usize,
    y: f64,
) -> Option<usize> {
    match pinned {
        Some(plus) if y >= f64::from(plus.top) => Some(count),
        // only the rows that fit whole are drawn: what is left above the `+` row is no row
        Some(_) => {
            let end = count.min(layout.scroll + layout.fitting(area.top + area.height));
            layout.row_at(y).filter(|&index| index < end)
        }
        None => layout.row_at(y),
    }
}

/// The rows as the list draws them: `▾`/`▸` as expanders, inactive (and `dragged`) ones dim with their mark not
/// underlined, links underlined; the one showing its close button (`closing`) keeps room for it
fn list_rows(
    rows: &[TreeviewRow],
    dragged: Option<&WorldTreePath>,
    closing: Option<usize>,
) -> Vec<TreeRow<Option<WorldTreePath>>> {
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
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
            let icon = (row.app_icon.as_deref()).and_then(|app_id| icons::apps().get_app(app_id));
            let label = match icon {
                Some(_) => without_generic_icon(label),
                None => label,
            };
            TreeRow {
                lead,
                icon,
                color: row.color,
                expander,
                dim: is_inactive(row) || dragged == Some(&row.path),
                underline: row.link,
                cut: if closing == Some(index) {
                    close_width()
                } else {
                    0.0
                },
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

/// Its label starts with a `▾`/`▸` that collapses or expands it when clicked
fn has_triangle(row: &TreeviewRow) -> bool {
    row.label.starts_with(['▾', '▸'])
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(pointer.press.as_ref().is_some_and(|press| press.dragging));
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
        let response = pointer.handle_mouse(
            &mouse(on_plus, press(BTN_LEFT)),
            true,
            &rows,
            &general,
            size,
        );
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
        assert_eq!(menu.items.len(), NEW_APPLETS.len());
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
        assert_eq!(
            pointer.press.as_ref().map(|press| &press.path),
            Some(&rows[3].path)
        );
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
        assert!(pointer.press.is_none());
        let last = [20.0, f64::from(TOP_PAD + 3.5 * row_height())];
        pointer.handle_mouse(&mouse(last, press), true, &rows, &general, size);
        assert_eq!(
            pointer.press.as_ref().map(|press| &press.path),
            Some(&rows[3].path)
        );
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
        assert_eq!(menu.items.len(), node_items(true, true).len());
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
