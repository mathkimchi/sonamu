//! A right-click menu: a column of items over what was clicked (the treeview's, the zoom-out view's, the project
//! view's)

use super::{
    BTN_LEFT, POPUP_PAD, Rows, frame, guide, popup_bg, raised_bg, row_height, text, with_opacity,
};
use sonamu_common::settings;
use sonamu_ui::{
    ui_element::{Style, UIElement, UITree, font_size},
    ui_event::{MouseEvent, MouseEventKind},
};

pub trait MenuItem: Clone {
    fn label(&self) -> String;
    /// The items it opens in its place (eg "New child ›"), instead of being chosen
    fn submenu(&self) -> Option<Vec<Self>> {
        None
    }
}

pub struct Menu<I> {
    /// Where it was opened; it is moved to fit (`rect`)
    position: [f32; 2],
    pub items: Vec<I>,
    hovered: Option<usize>,
}

/// What a mouse event did to an open menu (`Menu::handle_mouse`)
pub enum MenuEvent<I> {
    Stay {
        damaged: bool,
    },
    /// It closes, with the item chosen if any
    Close(Option<I>),
}

impl<I: MenuItem> Menu<I> {
    pub const fn new(items: Vec<I>, position: [f32; 2]) -> Self {
        Self {
            position,
            items,
            hovered: None,
        }
    }

    /// `event` is relative to where it is drawn, at `size`; `None` if the event isn't the menu's
    pub fn handle_mouse(&mut self, event: &MouseEvent, size: [f32; 2]) -> Option<MenuEvent<I>> {
        let item = self.item_at(event.position, size);
        Some(match event.kind {
            MouseEventKind::Motion => MenuEvent::Stay {
                damaged: std::mem::replace(&mut self.hovered, item) != item,
            },
            MouseEventKind::Button {
                button: BTN_LEFT,
                pressed: true,
            } => {
                let item = item.map(|index| self.items[index].clone());
                match item.as_ref().and_then(MenuItem::submenu) {
                    Some(items) => {
                        self.items = items;
                        self.hovered = None;
                        MenuEvent::Stay { damaged: true }
                    }
                    // a click elsewhere closes it
                    None => MenuEvent::Close(item),
                }
            }
            MouseEventKind::Button {
                button: BTN_LEFT,
                pressed: false,
            } => MenuEvent::Stay { damaged: false },
            MouseEventKind::Button { pressed: true, .. } => MenuEvent::Close(None),
            MouseEventKind::Button { .. } | MouseEventKind::Scroll { .. } => return None,
        })
    }

    /// `[x, y, width, height]` in an area of this size, moved left and up to fit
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

    pub fn render(&self, size: [f32; 2]) -> UITree {
        let palette = &settings::get().palette;
        let [x, y, width, height] = self.rect(size);
        let color = with_opacity(palette.fg);
        let rows = Rows::new(0.0);
        let items = self
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let background = (self.hovered == Some(index)).then_some(raised_bg(palette));
                let label = rows.text(text(item.label(), color), POPUP_PAD, width);
                rows.row(index, width, background, vec![label])
                    .with_pointer()
            })
            .collect();
        UITree::new_styled(
            UIElement::Backgrounded(popup_bg(palette)),
            Style::absolute([x, y], [width, height]),
            vec![frame(guide(palette), 0.0, 1.0, Style::full_size(), items)],
        )
    }
}
