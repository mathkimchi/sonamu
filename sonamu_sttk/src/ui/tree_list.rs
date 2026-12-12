//! A tree shown as a list of indented rows (the project overview's sub-projects, the project manager, the file
//! manager, the world treeview): selection, scrolling, hover, keys and clicks alike everywhere.
//!
//! The applet owns its data and collapse state and hands the flattened rows each time; this keeps what the list is
//! doing (selection by id, so it survives rebuilds; a drag) and says what the applet should do (`TreeAction`).

use super::{INDENT, PAD, Rows, rect, with_opacity};
use sonamu_common::settings;
use sonamu_ui::{
    color::Color,
    text::Span,
    ui_element::{Image, Length, Style, UIElement, UITree, font_size},
    ui_event::{BTN_LEFT, KeySymbol, MouseEvent, MouseEventKind},
};

/// The share of a row's height at its top and at its bottom that drops between siblings
const EDGE_ZONE: f32 = 0.25;
const INSERT_LINE_HEIGHT: f32 = 3.0;

/// The expander's width (`▾`/`▸`, clicked to toggle), at the start of its row's text
fn expander_width() -> f32 {
    font_size()
}

/// Where a row's text (and expander) starts, from the area's left
fn text_left(depth: usize) -> f32 {
    PAD + depth as f32 * INDENT
}

/// One shown row
#[derive(Debug, Clone, PartialEq)]
pub struct TreeRow<Id> {
    pub id: Id,
    pub depth: usize,
    /// Before its text, not underlined (eg an inactive mark)
    pub lead: String,
    /// Icon and label
    pub text: String,
    /// Drawn before its text, in place of a Nerd Font icon (eg an app's)
    pub icon: Option<Image>,
    /// Else the palette's text color
    pub color: Option<Color>,
    /// `Some(collapsed)` if it has children
    pub expander: Option<bool>,
    /// Drawn at half alpha (eg inactive)
    pub dim: bool,
    pub underline: bool,
    /// After the text (eg `●`)
    pub mark: Option<(String, Color)>,
    /// Kept free at its right end (eg for a close button over it)
    pub cut: f32,
    /// Its own background in place of the hover's (eg a button's, which shows hover itself); the selection's wins
    pub background: Option<Color>,
}

impl<Id> TreeRow<Id> {
    /// A plain row
    pub fn new(id: Id, depth: usize, text: impl Into<String>) -> Self {
        Self {
            id,
            depth,
            lead: String::new(),
            text: text.into(),
            icon: None,
            color: None,
            expander: None,
            dim: false,
            underline: false,
            mark: None,
            cut: 0.0,
            background: None,
        }
    }

    /// Its expander and lead, before its text
    fn head(&self) -> String {
        let expander = match self.expander {
            Some(true) => "▸ ",
            Some(false) => "▾ ",
            None => "",
        };
        format!("{expander}{}", self.lead)
    }
}

/// A row's head (expander, lead) and its text, underlined if `underline`: its text only. On one line, whatever
/// the applet's text holds (eg a file's name).
fn row_spans<Id>(row: &TreeRow<Id>, color: Color) -> [Span; 2] {
    let text = Span::new(super::one_line(&row.text), color);
    [
        Span::new(super::one_line(&row.head()), color),
        if row.underline {
            text.underlined()
        } else {
            text
        },
    ]
}

/// What a key or click asks the applet to do
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeAction<Id> {
    /// Not the list's
    Ignored,
    /// The selection, scroll or hover changed: redraw
    Moved,
    Open(Id),
    /// Collapse or expand it
    Toggle(Id),
    /// `dragged` (maybe no longer a row, if the rows changed since its press) was dropped on `onto` (never
    /// itself), at `zone`
    Drop {
        dragged: Id,
        onto: Id,
        zone: DropZone,
    },
}

/// Where in a row the pointer is: the middle drops into it, the edges next to it
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DropZone {
    Top,
    #[default]
    Middle,
    Bottom,
}
impl DropZone {
    /// At `within` its row (0: its top, 1: its bottom)
    pub fn at(within: f32) -> Self {
        if within < EDGE_ZONE {
            Self::Top
        } else if within > 1.0 - EDGE_ZONE {
            Self::Bottom
        } else {
            Self::Middle
        }
    }
}

/// Where a drag over a row at `depth`, `width` wide, drops (in the row): a line between siblings, else a border
/// around the row (into it)
pub fn drop_marker(depth: usize, zone: DropZone, width: f32) -> UITree {
    let color = with_opacity(settings::get().palette.accent);
    let line_left = text_left(depth);
    let line_top = match zone {
        DropZone::Middle => {
            return UITree::leaf_styled(
                UIElement::border(color),
                Style {
                    border: Length::uniform_rect(Length::Px(2.0)),
                    ..Style::absolute([2.0, 0.0], [(width - 4.0).max(0.0), super::row_height()])
                },
            );
        }
        DropZone::Top => 0.0,
        DropZone::Bottom => super::row_height() - INSERT_LINE_HEIGHT,
    };
    rect(
        color,
        [line_left, line_top],
        [(width - line_left - 4.0).max(0.0), INSERT_LINE_HEIGHT],
    )
}

/// A left press on a row, until its release
struct Press<Id> {
    id: Id,
    position: [f64; 2],
    /// Once moved far enough to drag: where on the hovered row it would drop
    drag: Option<DropZone>,
    /// On the row that was selected, so its release (unless dragged) opens it
    opens: bool,
}

/// A move from a row, by depth only
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    /// The next / previous row, wrapping around
    Next,
    Prev,
    Parent,
    /// The nth child (from 0)
    Child(usize),
    LastChild,
    /// Among its siblings, clamped at the first / last (none that way: no move)
    Sibling(isize),
}

/// The row a move from `from` (a row of `depths`; none from a row past them) lands on; from no row, children are
/// the top level's
pub fn target(depths: &[usize], from: Option<usize>, to: Move) -> Option<usize> {
    let count = depths.len();
    // rows under `from` (all, from no row) one level deeper (the top level)
    let children = || {
        let (start, depth) = from.map_or((0, 0), |from| (from + 1, depths[from] + 1));
        (start..count)
            .take_while(move |&row| depths[row] >= depth)
            .filter(move |&row| depths[row] == depth)
    };
    let siblings = |from: usize, ahead: bool| {
        let depth = depths[from];
        let rows: Box<dyn Iterator<Item = usize>> = if ahead {
            Box::new(from + 1..count)
        } else {
            Box::new((0..from).rev())
        };
        rows.take_while(move |&row| depths[row] >= depth)
            .filter(move |&row| depths[row] == depth)
    };
    match (to, from) {
        (_, Some(from)) if from >= count => None,
        (_, None) if count == 0 => None,
        (Move::Next, None) => Some(0),
        (Move::Prev, None) => Some(count - 1),
        (Move::Next, Some(from)) => Some((from + 1) % count),
        (Move::Prev, Some(from)) => Some((from + count - 1) % count),
        (Move::Parent | Move::Sibling(_), None) => None,
        (Move::Parent, Some(from)) => (0..from).rev().find(|&row| depths[row] < depths[from]),
        (Move::Child(index), _) => children().nth(index),
        (Move::LastChild, _) => children().last(),
        (Move::Sibling(shift), Some(from)) => {
            siblings(from, shift > 0).take(shift.unsigned_abs()).last()
        }
    }
}

/// Where the list is drawn, in the applet's coordinates
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TreeArea {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

/// What the list is doing: the selected row (by id), how far it's scrolled, which row the pointer is on
pub struct TreeList<Id> {
    /// Maybe not shown (filtered out, collapsed, gone): kept, so it comes back
    selected: Option<Id>,
    /// May be past the end after the rows shrink: read clamped (`scroll()`)
    scroll: usize,
    scrolled: super::ScrollSteps,
    /// As of the last pointer event: may be past the rows handed since
    hovered: Option<usize>,
    /// `1`-`9`, `0` move like traversal's (else they're the applet's, eg typed into a filter)
    numbers: bool,
    /// Rows can be dragged onto others (`TreeAction::Drop`); a click on the selected row opens it on release
    draggable: bool,
    /// Only while `draggable`
    press: Option<Press<Id>>,
}

impl<Id> Default for TreeList<Id> {
    fn default() -> Self {
        Self {
            selected: None,
            scroll: 0,
            scrolled: super::ScrollSteps::default(),
            hovered: None,
            numbers: true,
            draggable: false,
            press: None,
        }
    }
}

impl<Id: Clone + PartialEq> TreeList<Id> {
    pub fn new(numbers: bool) -> Self {
        Self {
            numbers,
            ..Self::default()
        }
    }

    /// With rows that can be dragged (`draggable`)
    #[must_use]
    pub fn draggable(mut self) -> Self {
        self.draggable = true;
        self
    }

    pub const fn selected(&self) -> Option<&Id> {
        self.selected.as_ref()
    }

    /// The selected row's index, if it is still shown
    pub fn selected_index(&self, rows: &[TreeRow<Id>]) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        rows.iter().position(|row| row.id == *selected)
    }

    /// Selects `id` (eg the world treeview's focus), scrolled into view
    pub fn set_selected(&mut self, id: Option<Id>, rows: &[TreeRow<Id>], area: &TreeArea) {
        self.selected = id;
        if let Some(index) = self.selected_index(rows) {
            self.scroll = super::scroll_to(self.scroll(rows.len(), area), index, shown(area));
        }
    }

    /// Selects row `index`, scrolled into view
    fn select(&mut self, index: usize, rows: &[TreeRow<Id>], area: &TreeArea) -> TreeAction<Id> {
        self.set_selected(Some(rows[index].id.clone()), rows, area);
        TreeAction::Moved
    }

    /// How far it's scrolled, clamped to `count` rows
    fn scroll(&self, count: usize, area: &TreeArea) -> usize {
        self.scroll.min(super::max_scroll(count, shown(area)))
    }

    /// Its rows' places (eg to draw over one), for `count` rows
    pub fn layout(&self, count: usize, area: &TreeArea) -> Rows {
        Rows::new(area.top).scrolled(self.scroll(count, area))
    }

    /// The row at `position`, if it is on one that is drawn (`draw`: the `shown` whole rows from the scroll)
    fn row_at(&self, count: usize, area: &TreeArea, [x, y]: [f64; 2]) -> Option<usize> {
        let inside = (f64::from(area.left)..f64::from(area.left + area.width)).contains(&x);
        let layout = self.layout(count, area);
        let row = layout.row_at(y)?;
        (inside && row < count.min(layout.scroll + shown(area))).then_some(row)
    }

    pub const fn hovered(&self) -> Option<usize> {
        self.hovered
    }

    /// The row being dragged, and where on the hovered row it would drop
    fn drag(&self) -> Option<(&Id, DropZone)> {
        let press = self.press.as_ref()?;
        Some((&press.id, press.drag?))
    }

    /// The row being dragged
    pub fn dragged(&self) -> Option<&Id> {
        self.drag().map(|(id, _)| id)
    }

    pub fn handle_key(
        &mut self,
        rows: &[TreeRow<Id>],
        key: KeySymbol,
        area: &TreeArea,
    ) -> TreeAction<Id> {
        let count = rows.len();
        let from = self.selected_index(rows);
        let depths: Vec<_> = rows.iter().map(|row| row.depth).collect();
        let shown = shown(area);
        let to = match key {
            _ if count == 0 => None,
            KeySymbol::ArrowKeyDown => super::step(from, true, count),
            KeySymbol::ArrowKeyUp => super::step(from, false, count),
            KeySymbol::PageDown => {
                Some(from.map_or(0, |from| (from + super::page(shown)).min(count - 1)))
            }
            KeySymbol::PageUp => {
                Some(from.map_or(0, |from| from.saturating_sub(super::page(shown))))
            }
            KeySymbol::Enter => {
                return from.map_or(TreeAction::Ignored, |from| {
                    TreeAction::Open(rows[from].id.clone())
                });
            }
            KeySymbol::ArrowKeyLeft | KeySymbol::ArrowKeyRight => {
                let collapse = matches!(key, KeySymbol::ArrowKeyLeft);
                let Some(from) = from else {
                    return TreeAction::Ignored;
                };
                // an expanded row collapses, a collapsed one expands; else to its parent / first child
                if rows[from].expander == Some(!collapse) {
                    return TreeAction::Toggle(rows[from].id.clone());
                }
                let to = if collapse {
                    Move::Parent
                } else {
                    Move::Child(0)
                };
                target(&depths, Some(from), to)
            }
            KeySymbol::Char(digit @ '0'..='9') if self.numbers => {
                let to = match digit {
                    '0' => Move::Parent,
                    '9' => Move::LastChild,
                    _ => Move::Child(digit as usize - '1' as usize),
                };
                target(&depths, from, to)
            }
            _ => None,
        };
        to.map_or(TreeAction::Ignored, |to| self.select(to, rows, area))
    }

    pub fn handle_mouse(
        &mut self,
        rows: &[TreeRow<Id>],
        event: &MouseEvent,
        area: &TreeArea,
    ) -> TreeAction<Id> {
        let count = rows.len();
        let row = self.row_at(count, area, event.position);
        match event.kind {
            MouseEventKind::Motion => {
                let mut moved = self.hovered != row;
                self.hovered = row;
                let zone = DropZone::at(self.layout(count, area).within(event.position[1]));
                if let Some(press) = &mut self.press
                    && (press.drag.is_some() || super::dragged(press.position, event.position))
                {
                    moved |= press.drag.replace(zone) != Some(zone);
                }
                if moved {
                    TreeAction::Moved
                } else {
                    TreeAction::Ignored
                }
            }
            MouseEventKind::Scroll { delta, v120, .. } => {
                let steps = self.scrolled.add(delta, v120) as isize;
                let max = super::max_scroll(count, shown(area));
                let scroll = self
                    .scroll(count, area)
                    .saturating_add_signed(steps)
                    .min(max);
                let moved = scroll != self.scroll;
                self.scroll = scroll;
                // the pointer is on another row now
                self.hovered = self.row_at(count, area, event.position);
                if moved {
                    TreeAction::Moved
                } else {
                    TreeAction::Ignored
                }
            }
            MouseEventKind::Button {
                button: BTN_LEFT,
                pressed: true,
            } => {
                let Some(index) = row else {
                    return TreeAction::Ignored;
                };
                let left = f64::from(area.left + text_left(rows[index].depth));
                let x = event.position[0];
                if rows[index].expander.is_some()
                    && (left..left + f64::from(expander_width())).contains(&x)
                {
                    TreeAction::Toggle(rows[index].id.clone())
                } else if self.draggable {
                    self.press = Some(Press {
                        id: rows[index].id.clone(),
                        position: event.position,
                        drag: None,
                        opens: self.selected_index(rows) == Some(index),
                    });
                    self.select(index, rows, area)
                } else if self.selected_index(rows) == Some(index) {
                    TreeAction::Open(rows[index].id.clone())
                } else {
                    self.select(index, rows, area)
                }
            }
            MouseEventKind::Button {
                button: BTN_LEFT,
                pressed: false,
            } => {
                let Some(press) = self.press.take() else {
                    return TreeAction::Ignored;
                };
                let onto = row.map(|index| rows[index].id.clone());
                match (onto, press.drag) {
                    (Some(onto), Some(zone)) if onto != press.id => TreeAction::Drop {
                        dragged: press.id,
                        onto,
                        zone,
                    },
                    // the drag ended
                    (_, Some(_)) => TreeAction::Moved,
                    (Some(onto), None) if press.opens && onto == press.id => TreeAction::Open(onto),
                    _ => TreeAction::Ignored,
                }
            }
            MouseEventKind::Button { .. } => TreeAction::Ignored,
        }
    }

    /// The rows, their backgrounds, guides and the scrollbar; `focused`: the selection is drawn as the keys'
    pub fn draw(&self, rows: &[TreeRow<Id>], area: &TreeArea, focused: bool) -> Vec<UITree> {
        let palette = &settings::get().palette;
        let count = rows.len();
        let layout = self.layout(count, area);
        let shown = shown(area);
        let selected = self.selected_index(rows);
        let drag = self.drag();
        let dragged = drag.map(|(id, _)| id);
        // no hover while dragging: the drop marker shows where
        let hovered = self.hovered.filter(|_| dragged.is_none());
        let mut drawn: Vec<UITree> = (layout.scroll..count.min(layout.scroll + shown))
            .map(|index| {
                let row = &rows[index];
                let is_dragged = dragged == Some(&row.id);
                let background = if selected == Some(index) {
                    Some(if focused {
                        super::selected_bg(palette)
                    } else {
                        super::raised_bg(palette)
                    })
                } else {
                    row.background
                        .or_else(|| (hovered == Some(index)).then(|| super::raised_bg(palette)))
                };
                let dim = row.dim || is_dragged;
                let mut parts: Vec<UITree> = (0..row.depth)
                    .map(|level| {
                        rect(
                            super::guide(palette),
                            [PAD + level as f32 * INDENT + INDENT / 2.0 - 1.0, 0.0],
                            [2.0, layout.height],
                        )
                    })
                    .collect();
                let color = match row.color {
                    Some(Color([r, g, b, _])) if dim => Color([r, g, b, 0x80]),
                    Some(color) => with_opacity(color),
                    None if dim => with_opacity(palette.inactive),
                    None => with_opacity(palette.fg),
                };
                let left = text_left(row.depth);
                let [head, text] = row_spans(row, color);
                let head_end = left + super::text_width(&head.text);
                let right = area.width - row.cut;
                let text_end = match &row.icon {
                    None => {
                        let text_end = head_end + super::text_width(&text.text);
                        parts.push(layout.text(super::styled([head, text]), left, right));
                        text_end
                    }
                    // apart, to leave the image its place
                    Some(image) => {
                        let text_left = head_end + super::ICON_COLUMNS as f32 * super::char_width();
                        let text_end = text_left + super::text_width(&text.text);
                        parts.push(layout.text(super::styled([head]), left, right));
                        if text_left <= right {
                            parts.push(super::icon(image.clone(), [head_end, layout.text_top()]));
                        }
                        parts.push(layout.text(super::styled([text]), text_left, right));
                        text_end
                    }
                };
                if let Some((mark, mark_color)) = &row.mark {
                    let mark_left = text_end + super::char_width();
                    parts.push(layout.text(
                        super::text(mark.clone(), *mark_color),
                        mark_left,
                        right,
                    ));
                }
                if let Some((_, zone)) = drag
                    && self.hovered == Some(index)
                    && !is_dragged
                {
                    parts.push(drop_marker(row.depth, zone, area.width));
                }
                UITree::new_styled(
                    background.map_or(UIElement::Nothing, UIElement::Backgrounded),
                    Style::absolute(
                        [area.left, layout.top_of(index)],
                        [area.width, layout.height],
                    ),
                    parts,
                )
                .with_pointer()
            })
            .collect();
        drawn.extend(super::scrollbar(
            palette,
            area.left + super::scrollbar_x(area.width),
            [area.top, shown as f32 * layout.height],
            layout.scroll,
            shown,
            count,
        ));
        drawn
    }
}

/// How many rows fit in `area`
fn shown(area: &TreeArea) -> usize {
    Rows::new(area.top).fitting(area.top + area.height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{char_width, row_height};
    use sonamu_ui::ui_element::CharCellStyle;

    fn rows(depths: &[usize]) -> Vec<TreeRow<usize>> {
        (0..)
            .zip(depths)
            .map(|(id, &depth)| TreeRow::new(id, depth, format!("row {id}")))
            .collect()
    }

    fn area(shown: usize) -> TreeArea {
        TreeArea {
            left: 0.0,
            top: 0.0,
            width: 400.0,
            height: shown as f32 * row_height(),
        }
    }

    fn press(
        list: &mut TreeList<usize>,
        rows: &[TreeRow<usize>],
        area: &TreeArea,
        [x, row]: [f32; 2],
    ) -> TreeAction<usize> {
        let y = (row + 0.5) * row_height();
        let event = MouseEvent {
            position: [f64::from(x), f64::from(y)],
            kind: MouseEventKind::Button {
                button: BTN_LEFT,
                pressed: true,
            },
            time_msec: None,
        };
        list.handle_mouse(rows, &event, area)
    }

    /// The underline is under the name only: not its expander nor its lead (eg the inactive mark)
    #[test]
    fn underline_skips_lead() {
        let row = TreeRow {
            expander: Some(false),
            lead: "☾ ".to_string(),
            underline: true,
            ..TreeRow::new(0, 0, "abc")
        };
        let [head, text] = row_spans(&row, Color::WHITE);
        assert_eq!(
            (head.text.as_str(), head.style),
            ("▾ ☾ ", CharCellStyle::UNSTYLED)
        );
        assert_eq!(
            (text.text.as_str(), text.style),
            ("abc", CharCellStyle::UNDERLINE)
        );
    }

    #[test]
    fn a_row_is_one_line() {
        let row = TreeRow {
            lead: "a\n".to_string(),
            ..TreeRow::new(0, 0, "b\nc")
        };
        let [head, text] = row_spans(&row, Color::WHITE);
        assert_eq!((head.text.as_str(), text.text.as_str()), ("a ", "b c"));
    }

    #[test]
    fn target_moves() {
        let depths = [0, 1, 1, 2, 0];
        assert_eq!(target(&depths, Some(0), Move::Child(1)), Some(2));
        assert_eq!(target(&depths, Some(0), Move::LastChild), Some(2));
        assert_eq!(target(&depths, Some(3), Move::Parent), Some(2));
        assert_eq!(target(&depths, Some(0), Move::Parent), None);
        assert_eq!(target(&depths, Some(1), Move::Sibling(1)), Some(2));
        assert_eq!(target(&depths, Some(1), Move::Sibling(5)), Some(2));
        assert_eq!(target(&depths, Some(2), Move::Sibling(1)), None);
        assert_eq!(target(&depths, None, Move::Child(0)), Some(0));
        assert_eq!(target(&depths, None, Move::Child(1)), Some(4));
        assert_eq!(target(&depths, None, Move::Child(2)), None);
        assert_eq!(target(&depths, Some(4), Move::Next), Some(0));
        assert_eq!(target(&depths, Some(0), Move::Prev), Some(4));
        assert_eq!(target(&[], None, Move::Next), None);
        // a row that is gone
        for to in [Move::Next, Move::Parent, Move::Child(0), Move::Sibling(1)] {
            assert_eq!(target(&depths, Some(5), to), None);
        }
    }

    #[test]
    fn keys() {
        let mut rows = rows(&[0, 1, 0]);
        let area = area(10);
        let mut list = TreeList::new(true);
        assert_eq!(
            list.handle_key(&rows, KeySymbol::ArrowKeyDown, &area),
            TreeAction::Moved
        );
        assert_eq!(list.selected_index(&rows), Some(0));
        assert_eq!(
            list.handle_key(&rows, KeySymbol::Char('1'), &area),
            TreeAction::Moved
        );
        assert_eq!(list.selected_index(&rows), Some(1));
        assert_eq!(
            list.handle_key(&rows, KeySymbol::Char('0'), &area),
            TreeAction::Moved
        );
        assert_eq!(list.selected_index(&rows), Some(0));
        assert_eq!(
            list.handle_key(&rows, KeySymbol::Char('9'), &area),
            TreeAction::Moved
        );
        assert_eq!(list.selected_index(&rows), Some(1));
        assert_eq!(
            list.handle_key(&rows, KeySymbol::Enter, &area),
            TreeAction::Open(1)
        );
        // a leaf: Left goes to its parent
        assert_eq!(
            list.handle_key(&rows, KeySymbol::ArrowKeyLeft, &area),
            TreeAction::Moved
        );
        assert_eq!(list.selected_index(&rows), Some(0));
        rows[0].expander = Some(false);
        assert_eq!(
            list.handle_key(&rows, KeySymbol::ArrowKeyLeft, &area),
            TreeAction::Toggle(0)
        );
        rows[0].expander = Some(true);
        assert_eq!(
            list.handle_key(&rows, KeySymbol::ArrowKeyRight, &area),
            TreeAction::Toggle(0)
        );
        list.numbers = false;
        assert_eq!(
            list.handle_key(&rows, KeySymbol::Char('1'), &area),
            TreeAction::Ignored
        );
        assert_eq!(
            list.handle_key(&rows, KeySymbol::Char('x'), &area),
            TreeAction::Ignored
        );
        assert_eq!(
            list.handle_key(&[], KeySymbol::ArrowKeyDown, &area),
            TreeAction::Ignored
        );
        assert_eq!(
            list.handle_key(&[], KeySymbol::Enter, &area),
            TreeAction::Ignored
        );
    }

    #[test]
    fn numbers_from_no_selection() {
        let rows = rows(&[0, 1, 0]);
        let mut list = TreeList::new(true);
        assert_eq!(
            list.handle_key(&rows, KeySymbol::Char('2'), &area(10)),
            TreeAction::Moved
        );
        assert_eq!(list.selected_index(&rows), Some(2));
        let mut list = TreeList::new(true);
        assert_eq!(
            list.handle_key(&rows, KeySymbol::Char('3'), &area(10)),
            TreeAction::Ignored
        );
        assert_eq!(list.selected(), None);
    }

    #[test]
    fn selection_survives_rebuild() {
        let area = area(10);
        let mut list = TreeList::new(true);
        list.set_selected(Some(5), &rows(&[0; 8]), &area);
        assert_eq!(list.selected_index(&rows(&[0; 8])), Some(5));
        assert_eq!(list.selected_index(&rows(&[0; 4])), None);
        let mut moved = rows(&[0; 8]);
        moved.swap(1, 5);
        assert_eq!(list.selected_index(&moved), Some(1));
    }

    #[test]
    fn follows_selection() {
        let rows = rows(&[0; 20]);
        let area = area(5);
        let mut list = TreeList::new(true);
        list.set_selected(Some(12), &rows, &area);
        // row 12 is drawn in view: a click on the 5th shown row (12 - 8 = 4) opens it
        assert_eq!(
            press(&mut list, &rows, &area, [100.0, 4.0]),
            TreeAction::Open(12)
        );
    }

    #[test]
    fn clicks() {
        let mut rows = rows(&[0, 1, 0]);
        rows[0].expander = Some(false);
        let area = area(10);
        let mut list = TreeList::new(true);
        assert_eq!(
            press(&mut list, &rows, &area, [200.0, 1.0]),
            TreeAction::Moved
        );
        assert_eq!(list.selected_index(&rows), Some(1));
        assert_eq!(
            press(&mut list, &rows, &area, [200.0, 1.0]),
            TreeAction::Open(1)
        );
        let expander = PAD + char_width();
        assert_eq!(
            press(&mut list, &rows, &area, [expander, 0.0]),
            TreeAction::Toggle(0)
        );
        assert_eq!(
            press(&mut list, &rows, &area, [200.0, 7.0]),
            TreeAction::Ignored
        );
    }

    /// Part of a row is no row: only the rows that fit whole are drawn
    #[test]
    fn a_cut_off_row_is_not_hit() {
        let rows = rows(&[0; 20]);
        let area = TreeArea {
            height: 2.5 * row_height(),
            ..area(2)
        };
        let mut list = TreeList::new(true);
        assert_eq!(list.draw(&rows, &area, true).len(), 2 + 1, "2 rows, a bar");
        assert_eq!(
            press(&mut list, &rows, &area, [200.0, 1.9]),
            TreeAction::Ignored
        );
        assert_eq!(list.selected(), None);
        assert_eq!(
            press(&mut list, &rows, &area, [200.0, 1.0]),
            TreeAction::Moved
        );
    }

    fn pointer(
        list: &mut TreeList<usize>,
        rows: &[TreeRow<usize>],
        kind: MouseEventKind,
        [x, row]: [f32; 2],
    ) -> TreeAction<usize> {
        let event = MouseEvent {
            position: [f64::from(x), f64::from(row * row_height())],
            kind,
            time_msec: None,
        };
        list.handle_mouse(rows, &event, &area(10))
    }

    fn release() -> MouseEventKind {
        MouseEventKind::Button {
            button: BTN_LEFT,
            pressed: false,
        }
    }

    /// A drag drops onto the row under the pointer, at its zone; a click on the selected row opens it on release
    #[test]
    fn drags() {
        let rows = rows(&[0, 1, 0]);
        let mut list = TreeList::new(true).draggable();
        let area = area(10);
        assert_eq!(
            press(&mut list, &rows, &area, [200.0, 0.0]),
            TreeAction::Moved
        );
        assert_eq!(
            pointer(&mut list, &rows, MouseEventKind::Motion, [200.0, 2.1]),
            TreeAction::Moved
        );
        assert_eq!(list.dragged(), Some(&0));
        assert_eq!(
            pointer(&mut list, &rows, release(), [200.0, 2.1]),
            TreeAction::Drop {
                dragged: 0,
                onto: 2,
                zone: DropZone::Top
            }
        );
        assert_eq!(list.dragged(), None);

        // onto itself: nothing
        press(&mut list, &rows, &area, [200.0, 1.0]);
        pointer(&mut list, &rows, MouseEventKind::Motion, [300.0, 1.5]);
        assert_eq!(
            pointer(&mut list, &rows, release(), [300.0, 1.5]),
            TreeAction::Moved
        );

        // a click: the press selects, the release of a press on the selected row opens it
        assert_eq!(
            press(&mut list, &rows, &area, [200.0, 2.0]),
            TreeAction::Moved
        );
        assert_eq!(
            pointer(&mut list, &rows, release(), [200.0, 2.5]),
            TreeAction::Ignored
        );
        press(&mut list, &rows, &area, [200.0, 2.0]);
        assert_eq!(
            pointer(&mut list, &rows, release(), [200.0, 2.5]),
            TreeAction::Open(2)
        );
    }

    #[test]
    fn drop_zones() {
        assert_eq!(DropZone::at(0.1), DropZone::Top);
        assert_eq!(DropZone::at(0.5), DropZone::Middle);
        assert_eq!(DropZone::at(0.9), DropZone::Bottom);
    }

    #[test]
    fn wheel_scrolls() {
        let rows = rows(&[0; 20]);
        let area = area(5);
        let mut list = TreeList::new(true);
        let scroll = MouseEvent {
            position: [10.0, 10.0],
            kind: MouseEventKind::Scroll {
                delta: [0.0, 0.0],
                v120: Some([0, 120]),
                stop: [false; 2],
                ctrl: false,
                logo: false,
            },
            time_msec: None,
        };
        assert_eq!(list.handle_mouse(&rows, &scroll, &area), TreeAction::Moved);
        // row 0 is scrolled away: the first shown row is row 1
        assert_eq!(
            press(&mut list, &rows, &area, [200.0, 0.0]),
            TreeAction::Moved
        );
        assert_eq!(list.selected_index(&rows), Some(1));
    }

    /// xorshift, so a failing seed replays
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    /// A random forest in pre-order: each row's depth and parent row
    fn random_forest(rng: &mut Rng) -> (Vec<usize>, Vec<Option<usize>>) {
        let (mut depths, mut parents) = (Vec::new(), Vec::<Option<usize>>::new());
        for row in 0..rng.below(14) {
            // the previous row, or one of its ancestors, or none
            let mut parent = row.checked_sub(1);
            for _ in 0..rng.below(4) {
                parent = parent.and_then(|parent| parents[parent]);
            }
            depths.push(parent.map_or(0, |parent| depths[parent] + 1));
            parents.push(parent);
        }
        (depths, parents)
    }

    /// `target` agrees with the forest the depths come from
    #[test]
    fn target_matches_the_forest() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for _ in 0..3000 {
            let (depths, parents) = random_forest(&mut rng);
            let count = depths.len();
            let children = |of: Option<usize>| -> Vec<usize> {
                (0..count).filter(|&row| parents[row] == of).collect()
            };
            for from in (0..count).map(Some).chain([None]) {
                let mine = children(from);
                for index in 0..4 {
                    assert_eq!(
                        target(&depths, from, Move::Child(index)),
                        mine.get(index).copied()
                    );
                }
                assert_eq!(target(&depths, from, Move::LastChild), mine.last().copied());
                let Some(row) = from else { continue };
                assert_eq!(target(&depths, from, Move::Parent), parents[row]);
                let siblings = children(parents[row]);
                let at = siblings.iter().position(|&sibling| sibling == row).unwrap();
                for shift in [-3_isize, -1, 1, 2] {
                    // clamped at the ends, unless there is none that way
                    let expected = if shift > 0 {
                        (at + 1 < siblings.len())
                            .then(|| siblings[(at + shift.unsigned_abs()).min(siblings.len() - 1)])
                    } else {
                        (at > 0).then(|| siblings[at.saturating_sub(shift.unsigned_abs())])
                    };
                    assert_eq!(
                        target(&depths, from, Move::Sibling(shift)),
                        expected,
                        "{depths:?} from {row} by {shift}"
                    );
                }
                assert_eq!(target(&depths, from, Move::Next), Some((row + 1) % count));
            }
        }
    }

    /// Random keys and pointer events while the rows and area change under it: what it returns is about rows
    /// shown, a selection moved to is scrolled into view, and drawing never fails
    #[test]
    fn random_use_stays_consistent() {
        let keys = [
            KeySymbol::ArrowKeyDown,
            KeySymbol::ArrowKeyUp,
            KeySymbol::ArrowKeyLeft,
            KeySymbol::ArrowKeyRight,
            KeySymbol::PageDown,
            KeySymbol::PageUp,
            KeySymbol::Enter,
            KeySymbol::Char('0'),
            KeySymbol::Char('2'),
            KeySymbol::Char('9'),
        ];
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        for _ in 0..300 {
            let mut list = TreeList::new(true);
            if rng.below(2) == 0 {
                list = list.draggable();
            }
            let mut rows = rows(&random_forest(&mut rng).0);
            let mut area = area(1 + rng.below(6));
            for _ in 0..200 {
                let (mut keyed, mut pointed) = (false, false);
                let action = match rng.below(9) {
                    0 => {
                        // a filter or collapse: some rows go, ids kept
                        if rng.below(2) == 0 {
                            let mut depths = random_forest(&mut rng).0;
                            depths.truncate(rows.len() + 3);
                            let mut fresh = self::rows(&depths);
                            for row in &mut fresh {
                                row.expander = [None, Some(true), Some(false)][rng.below(3)];
                            }
                            rows = fresh;
                        } else {
                            area.top = rng.below(3) as f32 * 7.0;
                            area.height = (rng.below(8) as f32) * row_height() / 1.5;
                        }
                        continue;
                    }
                    1..=3 => {
                        keyed = true;
                        list.handle_key(&rows, keys[rng.below(keys.len())], &area)
                    }
                    _ => {
                        let position = [
                            rng.below(500) as f64 - 50.0,
                            rng.below(12) as f64 * f64::from(row_height()) / 2.0 - 10.0,
                        ];
                        let kind = match rng.below(4) {
                            0 => MouseEventKind::Motion,
                            1 => MouseEventKind::Scroll {
                                delta: [0.0, 0.0],
                                v120: Some([0, [-240, -120, 60, 120, 360][rng.below(5)]]),
                                stop: [false; 2],
                                ctrl: false,
                                logo: false,
                            },
                            _ => MouseEventKind::Button {
                                button: BTN_LEFT,
                                pressed: rng.below(2) == 0,
                            },
                        };
                        pointed = !matches!(kind, MouseEventKind::Button { .. });
                        let event = MouseEvent {
                            position,
                            kind,
                            time_msec: None,
                        };
                        list.handle_mouse(&rows, &event, &area)
                    }
                };
                let shown_id = |id: &usize| rows.iter().any(|row| row.id == *id);
                // by the pointer: on a row that is drawn
                let drawn_id = |id: &usize| {
                    let scroll = list.scroll(rows.len(), &area);
                    let drawn = rows.iter().skip(scroll).take(shown(&area));
                    keyed || drawn.into_iter().any(|row| row.id == *id)
                };
                match &action {
                    TreeAction::Open(id) | TreeAction::Toggle(id) => {
                        assert!(shown_id(id) && drawn_id(id));
                    }
                    TreeAction::Drop { dragged, onto, .. } => {
                        assert!(dragged != onto && drawn_id(onto));
                    }
                    TreeAction::Moved if keyed => {
                        let index = list.selected_index(&rows).unwrap();
                        let scroll = list.scroll(rows.len(), &area);
                        assert!(
                            (scroll..scroll + shown(&area)).contains(&index),
                            "row {index} not in view from {scroll}"
                        );
                    }
                    _ => {}
                }
                // only these find the row under the pointer again
                if pointed {
                    assert!(list.hovered().is_none_or(|row| row < rows.len()));
                }
                list.draw(&rows, &area, true);
            }
        }
    }
}
