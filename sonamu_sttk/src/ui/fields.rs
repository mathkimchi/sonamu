//! Form fields (eg the settings editor's): a one-line text input, toggles, choices and color swatches

use super::{Rows, guide};
use sonamu_common::{clipboard, settings::Palette};
use sonamu_ui::{
    color::Color,
    text::Span,
    ui_element::{CharCellStyle, Style, UIElement, UITree, font_size},
    ui_event::{KeyModifiers, KeySymbol},
};

/// What a key did to a `TextInput`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edit {
    /// Not a text key, or nothing to do (eg Backspace at the start)
    Ignored,
    Changed,
    /// The cursor moved, or the selection ended; the text is the same
    Moved,
    /// Enter
    Commit,
    /// Esc
    Cancel,
}

/// One line of text being typed, with a cursor
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextInput {
    pub text: String,
    /// A byte index in `text`; read through `cursor()`, as `text` may have been replaced since it was set
    cursor: usize,
    /// All of `text` is selected: the first char typed replaces it, Backspace clears it, arrows keep it
    selected: bool,
}
impl TextInput {
    /// The cursor at the end
    #[must_use]
    pub fn new(text: String) -> Self {
        Self {
            cursor: text.len(),
            text,
            selected: false,
        }
    }

    /// Like `new`, all of it selected (eg an old name or url to edit or replace)
    #[must_use]
    pub fn selected(text: String) -> Self {
        Self {
            selected: true,
            ..Self::new(text)
        }
    }

    /// Replaces the text, the cursor at its end
    pub fn set(&mut self, text: String) {
        *self = Self::new(text);
    }

    /// Inserts at the cursor, replacing the selection
    pub fn insert(&mut self, text: &str) {
        if std::mem::take(&mut self.selected) {
            self.text.clear();
        }
        self.cursor = self.cursor();
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    /// The cursor, within `text` and on a char boundary
    fn cursor(&self) -> usize {
        self.text.floor_char_boundary(self.cursor)
    }

    /// The chars before the cursor
    #[must_use]
    pub fn cursor_chars(&self) -> usize {
        self.text[..self.cursor()].chars().count()
    }

    /// The cursor is after the last char
    #[must_use]
    pub fn at_end(&self) -> bool {
        self.cursor() == self.text.len()
    }

    /// Typing, Backspace, Left/Right; Enter commits, Esc cancels; Ctrl(+Shift)+V pastes, Ctrl(+Shift)+C copies
    /// the selection
    pub fn handle_key(&mut self, symbol: KeySymbol, modifiers: KeyModifiers) -> Edit {
        match (symbol, modifiers) {
            (KeySymbol::Char('v'), KeyModifiers::CTRL)
            | (KeySymbol::Char('V'), KeyModifiers::CTRL_SHIFT) => {
                let Some(text) = clipboard::paste() else {
                    return Edit::Ignored;
                };
                self.insert(text.trim_end_matches(['\n', '\r']));
                return Edit::Changed;
            }
            (KeySymbol::Char('c'), KeyModifiers::CTRL)
            | (KeySymbol::Char('C'), KeyModifiers::CTRL_SHIFT)
                if self.selected =>
            {
                clipboard::copy(self.text.clone());
                return Edit::Ignored;
            }
            _ => {}
        }
        let text_key = !(modifiers.ctrl || modifiers.alt || modifiers.logo);
        let selected = self.selected;
        if selected {
            match symbol {
                KeySymbol::Backspace if text_key => {
                    self.set(String::new());
                    return Edit::Changed;
                }
                KeySymbol::Char(c) if text_key && !c.is_control() => self.set(String::new()),
                KeySymbol::ArrowKeyLeft | KeySymbol::ArrowKeyRight => self.selected = false,
                _ => {}
            }
        }
        self.cursor = self.cursor();
        let cursor = self.cursor;
        let before = self.text[..self.cursor]
            .chars()
            .next_back()
            .map(char::len_utf8);
        let after = self.text[self.cursor..].chars().next().map(char::len_utf8);
        match symbol {
            KeySymbol::Enter | KeySymbol::Char('\n' | '\r') => return Edit::Commit,
            KeySymbol::Escape => return Edit::Cancel,
            KeySymbol::ArrowKeyLeft => self.cursor -= before.unwrap_or(0),
            KeySymbol::ArrowKeyRight => self.cursor += after.unwrap_or(0),
            KeySymbol::Backspace if let Some(width) = before => {
                self.cursor -= width;
                self.text.remove(self.cursor);
                return Edit::Changed;
            }
            KeySymbol::Char(c) if !c.is_control() && text_key => {
                self.text.insert(self.cursor, c);
                self.cursor += c.len_utf8();
                return Edit::Changed;
            }
            _ => {}
        }
        if self.cursor == cursor && self.selected == selected {
            Edit::Ignored
        } else {
            Edit::Moved
        }
    }

    /// Its text on one line (it may start with a line break, eg a name from outside), with a cursor when `focused`
    /// (place with `Rows::text`)
    #[must_use]
    pub fn element(&self, focused: bool, palette: &Palette) -> UIElement {
        self.element_within(focused, palette, usize::MAX)
    }

    /// Like `element`, its start cut (`…`) as needed so the cursor shows within `columns`; selected text in the
    /// accent color
    #[must_use]
    pub fn element_within(&self, focused: bool, palette: &Palette, columns: usize) -> UIElement {
        super::styled(self.spans(focused, palette, columns))
    }

    /// `element_within`'s runs of text, for a field after other text on its line (eg a label). The cursor is a line
    /// at the left of the char after it (a space at the end), like the code editor's in insert mode: it takes no
    /// room of its own.
    #[must_use]
    pub fn spans(&self, focused: bool, palette: &Palette, columns: usize) -> [Span; 3] {
        let text = if self.selected {
            palette.accent
        } else {
            palette.fg
        };
        let (before, after) = self.text.split_at(self.cursor());
        let start = self.shown_from(columns);
        let before = match start {
            Some(start) => format!("…{}", shown(&before[start..])),
            None => shown(before),
        };
        let after = shown(after);
        let (at, after) = match after.chars().next() {
            Some(c) => (c.to_string(), after[c.len_utf8()..].to_owned()),
            None if focused => (" ".to_owned(), String::new()),
            None => (String::new(), String::new()),
        };
        let mut at = Span::new(at, text);
        if focused {
            at.style |= CharCellStyle::CURSOR_LINE;
        }
        [Span::new(before, text), at, Span::new(after, text)]
    }

    /// Where the text shown within `columns` starts, after a `…`, if its start is cut to keep the cursor shown
    fn shown_from(&self, columns: usize) -> Option<usize> {
        let before = &self.text[..self.cursor()];
        if super::columns(&shown(before)) < columns {
            return None;
        }
        // room for the `…` and the cursor's char
        let mut start = 0;
        while super::columns(&shown(&before[start..])) + 2 > columns && start < before.len() {
            start = before.ceil_char_boundary(start + 1);
        }
        Some(start)
    }

    /// Puts the cursor before char `index` (after the last if past it) and ends the selection, eg for a click
    /// where the caller draws the text itself (a char grid)
    pub fn move_to(&mut self, index: usize) {
        self.cursor = self
            .text
            .char_indices()
            .nth(index)
            .map_or(self.text.len(), |(at, _)| at);
        self.selected = false;
    }

    /// Puts the cursor at the char edge nearest `x` (px from the field's left, as `element_within(columns)` draws
    /// it) and ends the selection
    pub fn click(&mut self, x: f32, columns: usize) {
        self.cursor = self.cursor();
        let start = self.shown_from(columns);
        // the `…` is a column
        let mut left = f32::from(u8::from(start.is_some()));
        let column = x / super::char_width();
        let start = start.unwrap_or(0);
        self.cursor = self.text.len();
        for (index, c) in self.text[start..].char_indices() {
            let width = super::columns(&shown(&c.to_string())) as f32;
            if column < left + width / 2.0 {
                self.cursor = start + index;
                break;
            }
            left += width;
        }
        self.selected = false;
    }
}

/// A field's text on one line: a pasted line break shows as `↵`
fn shown(text: &str) -> String {
    super::one_line(&text.replace('\n', "↵"))
}

/// An on / off switch (place with `Rows::text`)
#[must_use]
pub fn toggle(on: bool, palette: &Palette) -> UIElement {
    if on {
        super::text("● on", palette.accent)
    } else {
        super::text("○ off", palette.inactive)
    }
}

/// One of several values, changed with Left / Right or clicks (`cycle`) (place with `Rows::text`)
#[must_use]
pub fn choice(value: &str, palette: &Palette) -> UIElement {
    super::spans([
        ("‹ ".to_owned(), palette.inactive),
        (value.to_owned(), palette.fg),
        (" ›".to_owned(), palette.inactive),
    ])
}

/// The index after (`forward`) or before `current` of `count` options, wrapping around
#[must_use]
pub const fn cycle(count: usize, current: usize, forward: bool) -> usize {
    if count == 0 {
        0
    } else if forward {
        (current + 1) % count
    } else {
        (current + count - 1) % count
    }
}

/// How far a number field's +/- and slider steps: 1 for whole numbers and wide or unbounded ranges, finer for
/// narrow ones
#[must_use]
pub fn step_size(min: Option<f64>, max: Option<f64>, integer: bool) -> f64 {
    match (min, max) {
        _ if integer => 1.0,
        (Some(min), Some(max)) if max - min <= 2.0 => 0.05,
        (Some(min), Some(max)) if max - min <= 20.0 => 0.5,
        _ => 1.0,
    }
}

/// `value` one `step` up (`up`) or down, on the step grid, within `[min, max]` (`min`, should they cross)
#[must_use]
pub fn stepped(value: f64, step: f64, up: bool, (min, max): (Option<f64>, Option<f64>)) -> f64 {
    let next = snap(value + if up { step } else { -step }, step);
    within(next, min.unwrap_or(f64::MIN), max.unwrap_or(f64::MAX))
}

/// `value` in `[min, max]`; unlike `clamp`, `min` for a range that isn't one (`max < min`) rather than a panic
fn within(value: f64, min: f64, max: f64) -> f64 {
    value.min(max).max(min)
}

/// Where `value` is along a slider from `min` to `max` (0..=1; 0 for an empty range)
#[must_use]
#[expect(clippy::cast_possible_truncation, reason = "a fraction")]
pub fn slider_fraction(value: f64, min: f64, max: f64) -> f32 {
    if max > min {
        ((value - min) / (max - min)).clamp(0.0, 1.0) as f32
    } else {
        0.0
    }
}

/// The value at `fraction` along a slider from `min` to `max`, on the step grid
#[must_use]
pub fn slider_value(fraction: f64, min: f64, max: f64, step: f64) -> f64 {
    within(
        snap(min + fraction.clamp(0.0, 1.0) * (max - min), step),
        min,
        max,
    )
}

/// `value` rounded to a multiple of `step`, without float noise (eg 0.15, not 0.15000000000000002)
fn snap(value: f64, step: f64) -> f64 {
    ((value / step).round() * step * 1e6).round() / 1e6
}

/// A slider in a row of `rows`, from `left`, `width` wide, filled to `fraction` (place it in the row)
#[must_use]
pub fn slider(rows: &Rows, left: f32, width: f32, fraction: f32, palette: &Palette) -> UITree {
    let track = 4.0;
    let knob = 14.0;
    let middle = rows.height / 2.0;
    let at = left + fraction * width;
    UITree::new_styled(
        UIElement::Nothing,
        Style::absolute([0.0, 0.0], [left + width + knob, rows.height]),
        vec![
            super::rect(guide(palette), [left, middle - track / 2.0], [width, track]),
            super::rect(
                palette.accent,
                [left, middle - track / 2.0],
                [at - left, track],
            ),
            super::frame(
                palette.accent,
                knob / 2.0,
                knob / 2.0,
                Style::absolute([at - knob / 2.0, middle - knob / 2.0], [knob, knob]),
                Vec::new(),
            ),
        ],
    )
}

/// A square of `color` with a `guide` edge, at `left` in a row of `rows` (place it in the row, like `Rows::text`)
#[must_use]
pub fn swatch(rows: &Rows, left: f32, color: Color, palette: &Palette) -> UITree {
    let side = font_size();
    let top = (rows.height - side) / 2.0;
    UITree::new_styled(
        UIElement::Nothing,
        Style::absolute([left, top], [side, side]),
        vec![
            super::rect(guide(palette), [0.0, 0.0], [side, side]),
            super::rect(color, [1.0, 1.0], [side - 2.0, side - 2.0]),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(input: &mut TextInput, symbol: KeySymbol) -> Edit {
        input.handle_key(symbol, KeyModifiers::NONE)
    }

    #[test]
    fn typing_inserts_at_cursor() {
        let mut input = TextInput::new("ac".to_owned());
        assert_eq!(key(&mut input, KeySymbol::ArrowKeyLeft), Edit::Moved);
        assert_eq!(key(&mut input, KeySymbol::Char('b')), Edit::Changed);
        assert_eq!(input.text, "abc");
    }

    #[test]
    fn backspace_at_start_does_nothing() {
        let mut input = TextInput::new("é".to_owned());
        key(&mut input, KeySymbol::ArrowKeyLeft);
        assert_eq!(key(&mut input, KeySymbol::Backspace), Edit::Ignored);
        assert_eq!(key(&mut input, KeySymbol::ArrowKeyRight), Edit::Moved);
        assert_eq!(key(&mut input, KeySymbol::ArrowKeyRight), Edit::Ignored);
        assert_eq!(key(&mut input, KeySymbol::Backspace), Edit::Changed);
        assert_eq!(input.text, "");
    }

    /// #197: Ctrl+C copies a selected field (eg the url bar as it opens), Ctrl+V pastes over it
    #[test]
    fn copies_the_selection_and_pastes() {
        use sonamu_common::clipboard::{Request, Target, serve};
        use std::io::Write;

        let (requests, received) = calloop::channel::channel();
        serve(requests);
        let mut input = TextInput::selected("a.com".to_owned());
        let copy = input.handle_key(KeySymbol::Char('c'), KeyModifiers::CTRL);
        assert_eq!(copy, Edit::Ignored);
        assert!(matches!(
            received.try_recv(),
            Ok(Request::Copy(text, Target::Clipboard)) if text == "a.com"
        ));
        std::thread::spawn(move || {
            if let Ok(Request::Paste(fd, _)) = received.recv() {
                let _ = std::fs::File::from(fd).write_all(b"b.org\n");
            }
        });
        let paste = input.handle_key(KeySymbol::Char('v'), KeyModifiers::CTRL);
        assert_eq!(paste, Edit::Changed);
        assert_eq!(input.text, "b.org");
    }

    /// `text` is public: the cursor follows whatever is put there
    #[test]
    fn replaced_text_keeps_the_cursor_inside() {
        let mut input = TextInput::new("abcdef".to_owned());
        input.text = "é".to_owned();
        let _ = input.element(true, &Palette::default());
        assert_eq!(key(&mut input, KeySymbol::Char('x')), Edit::Changed);
        assert_eq!(input.text, "éx");
        // was after the `x`: now inside the `é`
        input.text = "aé".to_owned();
        input.cursor = 2;
        assert_eq!(key(&mut input, KeySymbol::Backspace), Edit::Changed);
        assert_eq!(input.text, "é");
    }

    #[test]
    fn element_is_one_line() {
        let input = TextInput::new("a\nb".to_owned());
        let UIElement::Text(spans) = input.element(true, &Palette::default()) else {
            panic!("text");
        };
        assert!(spans.iter().all(|span| !span.text.contains('\n')));
    }

    /// A long text is cut at its start, keeping the cursor (at the end) shown
    #[test]
    fn element_within_keeps_the_cursor() {
        let input = TextInput::new("abcdefgh".to_owned());
        let UIElement::Text(spans) = input.element_within(true, &Palette::default(), 5) else {
            panic!("text");
        };
        let text: String = spans.iter().map(|span| span.text.as_str()).collect();
        assert_eq!(text, "…fgh ");
        assert_eq!(cursor_at(&spans), Some(" "));
    }

    /// The span with the cursor line
    fn cursor_at(spans: &[Span]) -> Option<&str> {
        spans
            .iter()
            .find(|span| span.style.contains(CharCellStyle::CURSOR_LINE))
            .map(|span| span.text.as_str())
    }

    /// The cursor is a line on the char after it: it adds no text, and none without focus
    #[test]
    fn cursor_takes_no_room() {
        let mut input = TextInput::new("abc".to_owned());
        key(&mut input, KeySymbol::ArrowKeyLeft);
        let spans = input.spans(true, &Palette::default(), usize::MAX);
        let text: String = spans.iter().map(|span| span.text.as_str()).collect();
        assert_eq!((text.as_str(), cursor_at(&spans)), ("abc", Some("c")));
        let spans = input.spans(false, &Palette::default(), usize::MAX);
        assert_eq!(cursor_at(&spans), None);
    }

    #[test]
    fn selected_text_is_replaced_or_kept() {
        let mut input = TextInput::selected("old".to_owned());
        assert_eq!(key(&mut input, KeySymbol::Char('n')), Edit::Changed);
        assert_eq!(input.text, "n");
        let mut input = TextInput::selected("old".to_owned());
        assert_eq!(key(&mut input, KeySymbol::Backspace), Edit::Changed);
        assert_eq!(input.text, "");
        let mut input = TextInput::selected("old".to_owned());
        key(&mut input, KeySymbol::ArrowKeyLeft);
        assert_eq!(key(&mut input, KeySymbol::Char('x')), Edit::Changed);
        assert_eq!(input.text, "olxd");
        let mut input = TextInput::selected("old".to_owned());
        input.insert("new");
        assert_eq!((input.text.as_str(), input.cursor_chars()), ("new", 3));
    }

    /// A click goes to the nearest char edge, past the `…` of a cut start too, and ends the selection
    #[test]
    fn click_places_the_cursor() {
        let width = crate::ui::char_width();
        let mut input = TextInput::selected("abcd".to_owned());
        input.click(1.4 * width, usize::MAX);
        assert_eq!((input.cursor_chars(), input.selected), (1, false));
        input.click(1.6 * width, usize::MAX);
        assert_eq!(input.cursor_chars(), 2);
        input.click(100.0 * width, usize::MAX);
        assert_eq!(input.cursor_chars(), 4);
        input.click(-width, usize::MAX);
        assert_eq!(input.cursor_chars(), 0);
        // shown as `…fgh ` within 5 columns: column 2 is between `f` and `g`
        let mut input = TextInput::new("abcdefgh".to_owned());
        input.click(2.0 * width, 5);
        assert_eq!(input.cursor_chars(), 6);
    }

    #[test]
    fn enter_commits_escape_cancels() {
        let mut input = TextInput::new(String::new());
        assert_eq!(key(&mut input, KeySymbol::Enter), Edit::Commit);
        assert_eq!(key(&mut input, KeySymbol::Escape), Edit::Cancel);
    }

    #[test]
    fn steps_fit_the_range() {
        assert_eq!(step_size(Some(8.0), Some(64.0), false), 1.0);
        assert_eq!(step_size(Some(0.0), Some(1.0), false), 0.05);
        assert_eq!(step_size(Some(0.1), Some(2.0), false), 0.05);
        assert_eq!(step_size(Some(0.0), Some(16.0), false), 0.5);
        assert_eq!(step_size(Some(10.0), Some(60.0), true), 1.0);
        assert_eq!(step_size(None, None, false), 1.0);
    }

    #[test]
    fn stepping_snaps_and_clamps() {
        let range = (Some(0.0), Some(1.0));
        assert_eq!(stepped(0.1, 0.05, true, range), 0.15);
        assert_eq!(stepped(0.98, 0.05, true, range), 1.0);
        assert_eq!(stepped(0.02, 0.05, false, range), 0.0);
        assert_eq!(stepped(2.3, 1.0, true, (None, None)), 3.0);
        // not a range
        assert_eq!(stepped(0.5, 0.05, true, (Some(1.0), Some(0.0))), 1.0);
    }

    #[test]
    fn slider_maps_both_ways() {
        assert_eq!(slider_fraction(24.0, 8.0, 64.0), 16.0 / 56.0);
        assert_eq!(slider_value(0.5, 8.0, 64.0, 1.0), 36.0);
        assert_eq!(slider_value(-1.0, 8.0, 64.0, 1.0), 8.0);
        assert_eq!(slider_value(0.333, 0.0, 1.0, 0.05), 0.35);
        assert_eq!(slider_fraction(3.0, 5.0, 5.0), 0.0);
        assert_eq!(slider_value(0.5, 5.0, 5.0, 1.0), 5.0);
        assert_eq!(slider_value(0.5, 5.0, 4.0, 1.0), 5.0);
    }

    #[test]
    fn cycle_wraps() {
        assert_eq!(cycle(3, 2, true), 0);
        assert_eq!(cycle(3, 0, false), 2);
        assert_eq!(cycle(3, 1, true), 2);
    }
}
