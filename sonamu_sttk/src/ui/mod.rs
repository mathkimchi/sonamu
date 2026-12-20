//! Small helpers for applets that draw `UITree`s by hand: metrics, text, rects, frames and lists of rows.
//!
//! Everything is placed absolutely (`Style::absolute`); `Rows` draws a list and hit-tests it with the same numbers.

use sonamu_common::settings::Palette;
use sonamu_ui::{
    color::Color,
    display_units::DisplayContainerSize,
    text::Span,
    ui_element::{
        CharGrid, Image, Length, Style, UIElement, UITree, cell_height, cell_width, font_size,
    },
};

pub mod color_picker;
pub mod fields;
pub mod file_chooser;
pub mod file_tree;
pub mod menu;
pub mod path_input;
pub mod tree_list;

pub use sonamu_ui::ui_event::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};

/// How far the pointer moves while pressed before it's a drag
const DRAG_THRESHOLD: f64 = 12.0;

/// Two clicks on one thing within this are a double click (setting `double_click`)
pub fn double_click() -> std::time::Duration {
    sonamu_common::settings::get().double_click()
}

/// Whether the pointer moved far enough from `from` to `at` for a drag
pub fn dragged([x1, y1]: [f64; 2], [x2, y2]: [f64; 2]) -> bool {
    (x2 - x1).hypot(y2 - y1) > DRAG_THRESHOLD
}

/// `color` at the setting `opacity`, so what is behind it shows through
pub fn with_opacity(Color([r, g, b, _]): Color) -> Color {
    Color([r, g, b, sonamu_common::settings::alpha()])
}

// Backgrounds: translucent shades of the palette's `bg`, the same in every applet; text is the palette's
/// Behind an applet (hub, man page, editor, group overview, file manager header)
pub fn bg(palette: &Palette) -> Color {
    with_opacity(palette.bg)
}
/// Behind a panel or list (treeview, file list)
pub fn panel_bg(palette: &Palette) -> Color {
    with_opacity(palette.raised(5))
}
/// Bars (prompts, headers), hovered rows, the selected row of an unfocused list
pub fn raised_bg(palette: &Palette) -> Color {
    with_opacity(palette.raised(15))
}
/// The focused or selected row
pub fn selected_bg(palette: &Palette) -> Color {
    with_opacity(palette.tinted(25))
}
/// Behind menus and popups: opaque, as text behind showed through translucent ones (linear blending)
pub fn popup_bg(palette: &Palette) -> Color {
    let Color([r, g, b, _]) = palette.raised(10);
    Color([r, g, b, 0xFF])
}
/// Lines and frames
pub fn guide(palette: &Palette) -> Color {
    with_opacity(palette.raised(25))
}

/// Rows of the treeview, its menus and the group overview
pub fn row_height() -> f32 {
    font_size() + 14.0
}
/// Denser rows (status bar popups' lines)
pub fn compact_row_height() -> f32 {
    font_size() + 10.0
}
/// Space around content (eg the group overview's margin, the treeview's text inset)
pub const PAD: f32 = 16.0;
/// Room inside menus and popups (the treeview's, the bar's)
pub const POPUP_PAD: f32 = 12.0;
/// How far a tree's rows (treeview, file list) step in per level
pub const INDENT: f32 = 32.0;

/// `text` on one line: control characters (eg a line break in a file's name) become spaces. Text elements break
/// at `\n`, so text from outside goes through this before it is put in a row.
pub fn one_line(text: &str) -> String {
    text.replace(char::is_control, " ")
}

/// One run of text in one color
pub fn text(text: impl Into<String>, color: Color) -> UIElement {
    UIElement::Text(vec![Span::new(text, color)])
}

/// Runs of text, each in its color
pub fn spans(spans: impl IntoIterator<Item = (String, Color)>) -> UIElement {
    styled(
        spans
            .into_iter()
            .map(|(text, color)| Span::new(text, color)),
    )
}

/// Runs of text, each in its color and style (eg underlined)
pub fn styled(spans: impl IntoIterator<Item = Span>) -> UIElement {
    UIElement::Text(spans.into_iter().collect())
}

/// `element` over a container of `size`, `pad` in from each side (eg a message filling an applet)
pub fn inset(element: UIElement, size: DisplayContainerSize, pad: f32) -> UITree {
    UITree::leaf_styled(
        element,
        Style::absolute(
            [pad, pad],
            [size.width, size.height].map(|length| (length as f32 - 2.0 * pad).max(0.0)),
        ),
    )
}

/// A filled rectangle
pub fn rect(color: Color, position: [f32; 2], size: [f32; 2]) -> UITree {
    UITree::leaf_styled(
        UIElement::Backgrounded(color),
        Style::absolute(position, size),
    )
}

/// `style` with a border of `width` px (and corners of `radius`) around `children`, which are laid out inside it
pub fn frame(color: Color, radius: f32, width: f32, style: Style, children: Vec<UITree>) -> UITree {
    UITree::new_styled(
        UIElement::Bordered { color, radius },
        Style {
            border: Length::uniform_rect(Length::Px(width)),
            ..style
        },
        children,
    )
}

/// A character's advance in the monospace font (0.6 em, eg Noto Sans Mono's)
pub fn char_width() -> f32 {
    font_size() * 0.6
}

/// Character cells `text` takes, as drawn (`sonamu_ui::text::columns`)
pub fn columns(text: &str) -> usize {
    sonamu_ui::text::columns(text)
}

/// The width of `text` in the monospace font (at least)
pub fn text_width(text: &str) -> f32 {
    columns(text) as f32 * char_width()
}

/// Columns a Nerd Font icon and the space after it take (`icon` takes them too)
pub const ICON_COLUMNS: usize = 3;

/// `image` (eg an app's icon) in place of a Nerd Font icon: a `font_size()` square centered in its 2 columns, from
/// `[left, top]` (a line of text's)
pub fn icon(image: Image, [left, top]: [f32; 2]) -> UITree {
    let size = font_size();
    UITree::leaf_styled(
        UIElement::Image(image),
        Style::absolute([left + char_width() - size / 2.0, top], [size, size]),
    )
}

/// A vertical list of equal rows from `top`, the first `scroll` of them scrolled away.
///
/// Indices are the list's (not the shown rows'), for both drawing (`style`, `row`) and hit-testing (`row_at`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rows {
    pub top: f32,
    pub height: f32,
    pub scroll: usize,
}
impl Rows {
    /// Unscrolled, `row_height()` rows
    pub fn new(top: f32) -> Self {
        Self::with_height(top, row_height())
    }

    pub const fn with_height(top: f32, height: f32) -> Self {
        Self {
            top,
            height,
            scroll: 0,
        }
    }

    #[must_use]
    pub const fn scrolled(self, scroll: usize) -> Self {
        Self { scroll, ..self }
    }

    /// The top of row `index`, in the list's container
    pub fn top_of(&self, index: usize) -> f32 {
        self.top + (index as f32 - self.scroll as f32) * self.height
    }

    /// Row `index`, from `left`, `width` wide
    pub fn style(&self, index: usize, left: f32, width: f32) -> Style {
        Style::absolute([left, self.top_of(index)], [width, self.height])
    }

    /// Row `index` across `width`, with `background` behind `parts` (which are placed in the row)
    pub fn row(
        &self,
        index: usize,
        width: f32,
        background: Option<Color>,
        parts: Vec<UITree>,
    ) -> UITree {
        UITree::new_styled(
            background.map_or(UIElement::Nothing, UIElement::Backgrounded),
            self.style(index, 0.0, width),
            parts,
        )
    }

    /// Above a line of text centered in a row
    pub fn text_top(&self) -> f32 {
        (self.height - font_size()) / 2.0
    }

    /// `text` (eg from `text()`; one line: `one_line`) in a row, from `left` to `right`, centered, with room
    /// below for descenders
    pub fn text(&self, text: UIElement, left: f32, right: f32) -> UITree {
        let top = self.text_top();
        UITree::leaf_styled(
            text,
            Style::absolute([left, top], [(right - left).max(0.0), self.height - top]),
        )
    }

    /// The index of the row at `y` (it may be past the last row: `usize::MAX` for a `y` too far to count);
    /// `None` above the rows, or if `y` is NaN
    #[expect(clippy::cast_sign_loss, reason = "non-negative, since `y >= top`")]
    pub fn row_at(&self, y: f64) -> Option<usize> {
        let offset = (y - f64::from(self.top)) / f64::from(self.height);
        // the cast saturates
        (offset >= 0.0).then(|| self.scroll.saturating_add(offset as usize))
    }

    /// Where in its row `y` is, from 0 (its top) to 1
    pub fn within(&self, y: f64) -> f32 {
        ((y - f64::from(self.top)) / f64::from(self.height)).fract() as f32
    }

    /// How many rows fit in a container `height` tall (at least 1)
    #[expect(clippy::cast_sign_loss, reason = "non-negative, since it's at least 0")]
    pub fn fitting(&self, height: f32) -> usize {
        (((height - self.top) / self.height).floor().max(0.0) as usize).max(1)
    }
}

/// The scroll nearest `scroll` that shows row `index` with `shown` rows
pub fn scroll_to(scroll: usize, index: usize, shown: usize) -> usize {
    scroll.clamp((index + 1).saturating_sub(shown), index)
}

/// Touchpad scrolling (px) per step; a wheel notch is one
const SCROLL_STEP_PX: f64 = 30.0;

/// Mouse scrolling not yet a step: a step per wheel notch (hi-res ones' parts add up), or per `SCROLL_STEP_PX` of a
/// touchpad
#[derive(Default)]
pub struct ScrollSteps(f64);

impl ScrollSteps {
    /// The whole steps (positive down) after a scroll of `delta`, `v120` for a wheel. A delta that isn't a number
    /// is no scroll; more steps than an `i32` holds are `i32::MAX` (or `MIN`), which callers clamp to their list.
    pub fn add(&mut self, [_, y]: [f64; 2], v120: Option<[i32; 2]>) -> i32 {
        let delta = v120.map_or(y, |[_, v120]| f64::from(v120) / 120.0 * SCROLL_STEP_PX);
        if delta.is_finite() {
            self.0 += delta;
        }
        // the cast saturates
        let steps = (self.0 / SCROLL_STEP_PX).trunc() as i32;
        self.0 %= SCROLL_STEP_PX;
        steps
    }
}

// Char grids (hub, man page, buffer line)
/// Paints `row` of `grid` with `bg`
pub fn fill_row(grid: &mut CharGrid, row: usize, bg: Color) {
    for column in 0..grid.width() {
        grid.get_char_mut(row, column).set_bg(bg);
    }
}

/// Writes `text` from `column`, cut off at the grid's edge; returns the column after it
pub fn put(grid: &mut CharGrid, row: usize, column: usize, text: &str, fg: Color) -> usize {
    let mut end = column;
    for c in text.chars() {
        if end >= grid.width() {
            break;
        }
        grid.get_char_mut(row, end).set_char(c).set_fg(fg);
        end += 1;
    }
    end
}

/// A scrollbar's width (px)
const SCROLLBAR_WIDTH: f32 = 3.0;

/// The scrollbar beside a list showing `shown` of its `count` items from `start`, along `[top, height]` (px), centered
/// on `x`; none while all fit
pub fn scrollbar(
    palette: &Palette,
    x: f32,
    [top, height]: [f32; 2],
    start: usize,
    shown: usize,
    count: usize,
) -> Option<UITree> {
    if count <= shown {
        return None;
    }
    let count = count as f32;
    Some(rect(
        palette.inactive,
        [
            x - SCROLLBAR_WIDTH / 2.0,
            top + height * start as f32 / count,
        ],
        [SCROLLBAR_WIDTH, height * shown as f32 / count],
    ))
}

/// Where a scrollbar goes in an area `width` wide: in its right pad
pub fn scrollbar_x(width: f32) -> f32 {
    width - PAD / 2.0
}

/// `scrollbar` for a char grid `columns` wide whose rows `first..first + shown` show the list
pub fn grid_scrollbar(
    palette: &Palette,
    columns: usize,
    first: usize,
    start: usize,
    shown: usize,
    count: usize,
) -> Option<UITree> {
    let [cell_width, cell_height] = [cell_width(), cell_height()].map(|px| px as f32);
    scrollbar(
        palette,
        scrollbar_x(columns as f32 * cell_width),
        [first as f32 * cell_height, shown as f32 * cell_height],
        start,
        shown,
        count,
    )
}

/// The selection after Down (`down`) or Up in a list of `count`: stops at the ends; from none, the first or last
pub fn step(selected: Option<usize>, down: bool, count: usize) -> Option<usize> {
    let last = count.checked_sub(1)?;
    Some(match (selected, down) {
        (None, true) => 0,
        (None, false) => last,
        (Some(index), true) => (index + 1).min(last),
        (Some(index), false) => index.saturating_sub(1).min(last),
    })
}

/// How far PageUp/PageDown scroll with `shown` rows: all but one, which stays in view
pub const fn page(shown: usize) -> usize {
    if shown > 1 { shown - 1 } else { 1 }
}

/// The furthest `count` rows can scroll with `shown` rows: until the last one is at the bottom
pub const fn max_scroll(count: usize, shown: usize) -> usize {
    count.saturating_sub(shown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_at_matches_drawing() {
        let rows = Rows::with_height(8.0, 20.0).scrolled(3);
        for index in 3..10 {
            let top = f64::from(rows.top_of(index));
            assert_eq!(rows.row_at(top), Some(index));
            assert_eq!(rows.row_at(top + 19.9), Some(index));
        }
        assert_eq!(rows.row_at(7.9), None);
        assert!((rows.within(8.0 + 25.0) - 0.25).abs() < 1e-6);
    }

    #[test]
    fn row_at_far_away() {
        let rows = Rows::with_height(8.0, 20.0).scrolled(3);
        assert_eq!(rows.row_at(f64::NAN), None);
        assert_eq!(rows.row_at(f64::INFINITY), Some(usize::MAX));
        assert_eq!(rows.row_at(1e300), Some(usize::MAX));
    }

    /// Parts of a step add up; a scroll that isn't a number, or is huge, leaves the next ones as they were
    #[test]
    fn scroll_steps() {
        let mut steps = ScrollSteps::default();
        assert_eq!(steps.add([0.0, 0.0], Some([0, 60])), 0);
        assert_eq!(steps.add([0.0, 0.0], Some([0, 60])), 1);
        assert_eq!(steps.add([0.0, -SCROLL_STEP_PX * 2.5], None), -2);
        assert_eq!(steps.add([0.0, -SCROLL_STEP_PX * 0.5], None), -1);
        for odd in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(steps.add([0.0, odd], None), 0);
        }
        assert_eq!(steps.add([0.0, 1e300], None), i32::MAX);
        assert_eq!(steps.add([0.0, SCROLL_STEP_PX], None), 1);
    }

    #[test]
    fn one_line_has_no_breaks() {
        assert_eq!(one_line("a\nb\tc\u{1b}"), "a b c ");
        assert_eq!(one_line("plain é"), "plain é");
    }

    #[test]
    fn fitting_rows() {
        let rows = Rows::with_height(20.0, 20.0);
        assert_eq!(rows.fitting(100.0), 4);
        assert_eq!(rows.fitting(119.0), 4);
        assert_eq!(rows.fitting(10.0), 1);
    }

    #[test]
    fn scrolling() {
        assert_eq!(scroll_to(0, 7, 5), 3);
        assert_eq!(scroll_to(6, 2, 5), 2);
        assert_eq!(scroll_to(4, 5, 5), 4);
        assert_eq!(max_scroll(10, 4), 6);
        assert_eq!(max_scroll(3, 4), 0);
        assert_eq!(step(None, true, 3), Some(0));
        assert_eq!(step(None, false, 3), Some(2));
        assert_eq!(step(Some(2), true, 3), Some(2));
        assert_eq!(step(Some(0), false, 3), Some(0));
        assert_eq!(step(Some(1), true, 0), None);
    }
}
