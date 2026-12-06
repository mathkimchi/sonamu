//! Monospace text on a cell grid: each char takes whole cells (wide ones 2), no shaping

use crate::color::Color;
use unicode_width::UnicodeWidthChar as _;

/// Cells `c` takes: control chars 0, Nerd Font icons (private use areas) 2, else its Unicode width
pub fn char_columns(c: char) -> usize {
    match u32::from(c) {
        0xe000..=0xf8ff | 0xf0000.. => 2,
        _ if c.is_control() => 0,
        _ => c.width().unwrap_or(0),
    }
}

/// Cells `text` takes, summed over its lines
pub fn columns(text: &str) -> usize {
    text.chars().map(char_columns).sum()
}

/// A char placed on the cell grid
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlacedChar {
    pub character: char,
    pub color: Color,
    pub row: usize,
    pub column: usize,
    /// Cells it takes (1 or 2)
    pub columns: usize,
}

/// `spans`' chars on the grid, concatenated: `\n` starts a row; zero-width chars are left out
pub fn place(spans: &[(String, Color)]) -> impl Iterator<Item = PlacedChar> + '_ {
    let (mut row, mut column) = (0, 0);
    spans
        .iter()
        .flat_map(|(text, color)| text.chars().map(move |c| (c, *color)))
        .filter_map(move |(character, color)| {
            if character == '\n' {
                row += 1;
                column = 0;
                return None;
            }
            let columns = char_columns(character);
            let placed = PlacedChar {
                character,
                color,
                row,
                column,
                columns,
            };
            column += columns;
            (columns > 0).then_some(placed)
        })
}
