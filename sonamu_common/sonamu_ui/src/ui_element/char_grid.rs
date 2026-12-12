use crate::ui_element::{Dimension, Style, UIElement, UITree};
use crate::{
    color::Color,
    display_units::{DisplayContainerSize, ToPx},
};
use std::sync::atomic::{AtomicU32, Ordering};

/// Bits: 0 bold, 1 italic, 2 cursor line, 3 underline
#[repr(C)]
#[derive(
    Copy,
    Clone,
    bytemuck::Pod,
    bytemuck::Zeroable,
    Debug,
    Hash,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Default,
)]
pub struct CharCellStyle(pub u32);
impl CharCellStyle {
    pub const UNSTYLED: Self = Self(0);
    pub const BOLD: Self = Self(1 << 0);
    pub const ITALIC: Self = Self(1 << 1);
    pub const CURSOR_LINE: Self = Self(1 << 2);
    pub const UNDERLINE: Self = Self(1 << 3);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}
impl std::ops::BitOr for CharCellStyle {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}
impl std::ops::BitOrAssign for CharCellStyle {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Made so this can instantly be turned to bytes
/// REVIEW: rename to just `CharCell`?
#[repr(C)]
#[derive(
    Copy, Clone, bytemuck::Pod, bytemuck::Zeroable, Debug, Hash, PartialEq, Eq, PartialOrd, Ord,
)]
pub struct InternalCharCell {
    pub character: u32,
    /// RGBA
    pub fg: Color,
    /// RGBA
    pub bg: Color,
    pub style: CharCellStyle,
}
impl InternalCharCell {
    pub const fn set_char(&mut self, c: char) -> &mut Self {
        self.character = c as u32;
        self
    }
    pub const fn set_fg(&mut self, fg: Color) -> &mut Self {
        self.fg = fg;
        self
    }
    pub const fn set_bg(&mut self, bg: Color) -> &mut Self {
        self.bg = bg;
        self
    }

    pub fn combine_style(&mut self, new_style: CharCellStyle) -> &mut Self {
        self.style |= new_style;
        self
    }
}
impl Default for InternalCharCell {
    fn default() -> Self {
        Self {
            character: u32::from(' '),
            fg: Color::WHITE,
            bg: Color::TRANSPARENT,
            style: CharCellStyle::UNSTYLED,
        }
    }
}

/// Font height in px, as `f32` bits; set from the settings
static FONT_SIZE: AtomicU32 = AtomicU32::new(24.0_f32.to_bits());

/// Font height in px
pub fn font_size() -> f32 {
    f32::from_bits(FONT_SIZE.load(Ordering::Relaxed))
}

/// Font height in px, at least 1 (so a cell is never 0 px: grids divide by it).
/// Applets read it when they draw, so they should redraw after.
pub fn set_font_size(px: f32) {
    FONT_SIZE.store(px.max(1.0).to_bits(), Ordering::Relaxed);
}

/// Char grid cell height in px, at least 1
pub fn cell_height() -> u32 {
    font_size().round().to_px()
}

/// Char grid cell width in px, at least 1. The actual aspect ratio of DejaVu Mono is 1:1.933
pub fn cell_width() -> u32 {
    (font_size() / 1.933).ceil().to_px()
}

/// Cells in rows, each a char with its colors and style; drawn like a terminal.
/// `content.len() == width * height`: only made here, at that size.
#[derive(Debug, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct CharGrid {
    width: usize,
    height: usize,
    content: Vec<InternalCharCell>,
}
impl From<&str> for CharGrid {
    /// Makes width and height the smallest necessary to fit everything.
    fn from(raw_content: &str) -> Self {
        Self::new_monostyled(
            raw_content,
            Color::LIGHT_YELLOW,
            Color::TRANSPARENT,
            CharCellStyle::UNSTYLED,
        )
    }
}
impl CharGrid {
    /// TODO: make a CharGridSize struct?
    #[must_use]
    pub fn new_empty(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            content: vec![InternalCharCell::default(); width * height],
        }
    }

    /// Makes width and height the smallest necessary to fit everything.
    #[must_use]
    pub fn new_monostyled(raw_content: &str, fg: Color, bg: Color, style: CharCellStyle) -> Self {
        let width = raw_content
            .lines()
            .map(|line| line.chars().count())
            .max()
            .unwrap_or(0);
        let height = raw_content.lines().count();

        let mut s = Self {
            width,
            height,
            content: vec![
                InternalCharCell {
                    fg,
                    bg,
                    style,
                    character: u32::from(' ')
                };
                width * height
            ],
        };
        for (row, line_str) in raw_content.lines().enumerate() {
            for (col, c) in line_str.chars().enumerate() {
                s.get_char_mut(row, col).set_char(c);
            }
        }

        s
    }

    /// Returns (width, height)
    #[must_use]
    pub fn largest_fittable_size(container_size: DisplayContainerSize) -> (usize, usize) {
        (
            (container_size.width / cell_width()) as usize,
            (container_size.height / cell_height()) as usize,
        )
    }

    #[must_use]
    pub fn display_size(&self) -> DisplayContainerSize {
        let px = |cells: usize, cell: u32| {
            u32::try_from(cells).map_or(u32::MAX, |n| n.saturating_mul(cell))
        };
        DisplayContainerSize {
            width: px(self.width, cell_width()),
            height: px(self.height, cell_height()),
        }
    }

    #[must_use]
    pub const fn element(self) -> UIElement {
        UIElement::CharGrid(self)
    }

    #[must_use]
    pub fn contained_element(self) -> UITree {
        let size = self.display_size();
        UITree::leaf_styled(
            self.element(),
            Style {
                size: taffy::Size {
                    width: Dimension::Px(size.width as f32),
                    height: Dimension::Px(size.height as f32),
                },
                ..Default::default()
            },
        )
    }

    #[must_use]
    pub const fn width(&self) -> usize {
        self.width
    }

    #[must_use]
    pub const fn height(&self) -> usize {
        self.height
    }

    /// `content`'s index of the cell at `row`, `col`, which must be in the grid
    fn index(&self, row: usize, col: usize) -> usize {
        debug_assert!(
            row < self.height && col < self.width,
            "cell ({row}, {col}) outside a {} x {} grid",
            self.height,
            self.width
        );
        row * self.width + col
    }

    #[must_use]
    pub fn get_char(&self, row: usize, col: usize) -> InternalCharCell {
        self.content[self.index(row, col)]
    }

    pub fn get_char_mut(&mut self, row: usize, col: usize) -> &mut InternalCharCell {
        let index = self.index(row, col);
        &mut self.content[index]
    }

    #[must_use]
    pub fn content(&self) -> &[InternalCharCell] {
        &self.content
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sized by chars, CRLF lines included: every char lands in its row
    #[test]
    fn text_fits_its_grid() {
        let grid = CharGrid::from("x\r\ny\r\né日");
        assert_eq!((grid.width(), grid.height()), (2, 3));
        assert_eq!(grid.get_char(2, 1).character, u32::from('日'));
        assert_eq!(grid.get_char(1, 0).character, u32::from('y'));
    }

    #[test]
    fn no_text_is_an_empty_grid() {
        for text in ["", "\n\n"] {
            let grid = CharGrid::from(text);
            assert_eq!(grid.width() * grid.height(), 0, "{text:?}");
            assert_eq!(grid.content(), []);
        }
    }

    #[test]
    fn px_size_saturates() {
        assert_eq!(
            CharGrid::new_empty(usize::MAX, 0).display_size().width,
            u32::MAX
        );
    }
}
