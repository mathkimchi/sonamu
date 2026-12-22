//! The status bar (#150): a row at the top of every screen, drawn by the root, with popups under its segments.
//! See `CLAUDE.md` here.

pub mod applet;
mod calendar;
mod controls;
mod desktop;
mod hub;
mod launcher;
mod notification_list;
mod notifications;
mod resources;
mod side_view_menu;
mod system;
mod tray;
mod widgets;

use crate::icons::Icons;
use crate::ui::{
    self, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, POPUP_PAD, char_width, columns, text_width,
};
use chrono::{Local, NaiveDate};
use controls::Controls;
use launcher::Launcher;
use notifications::{CloseReason, Notifications};
use sonamu_common::{
    sap::session::SideView,
    settings::{Palette, Settings},
};
use sonamu_ui::{
    color::Color,
    display_units::ToPx,
    ui_element::{Image, Style, UIElement, UITree, font_size},
    ui_event::{KeyModifiers, KeySymbol, MouseEvent, MouseEventKind},
};
use std::sync::Arc;
use system::System;
use tray::Tray;
use widgets::{Cell, ScrollList};

/// Room between segments and at the bar's ends
const GAP: f32 = 12.0;

/// The bar's height (px), taken from the top of every screen
pub fn height() -> u32 {
    ui::row_height().ceil().to_px()
}

/// `text` on one line (`ui::one_line`: eg a line break in a notification's title becomes a space), cut to `max`
/// columns, with `…` if cut
fn cut(text: &str, max: usize) -> String {
    let text = ui::one_line(text);
    if columns(&text) <= max {
        return text;
    }
    let mut out = String::new();
    for c in text.chars() {
        if columns(&out) + columns(&c.to_string()) + 1 > max {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

/// `left` and then `right` at the end of `width` columns, `left` cut to fit
fn justified(width: usize, left: &str, right: &str) -> String {
    let left = cut(left, width.saturating_sub(columns(right) + 1));
    let pad = width.saturating_sub(columns(&left) + columns(right));
    format!("{left}{}{right}", " ".repeat(pad))
}

/// Runs of text, each in its color
type Spans = Vec<(String, Color)>;

fn columns_of(spans: &Spans) -> usize {
    spans.iter().map(|(text, _)| columns(text)).sum()
}

fn spans_width(spans: &Spans) -> f32 {
    spans.iter().map(|(text, _)| text_width(text)).sum()
}

/// What a segment of the bar is
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Segment {
    /// `▾`/`▴`: shows or hides the treeview
    Tree,
    /// Opens the app launcher
    Launcher,
    /// The date and time; opens the calendar
    Time,
    /// Battery, cpu and memory; opens the resources popup
    Resources,
    /// Wifi, bluetooth, volume and brightness; opens the hub
    Hub,
    /// The tray's icons (`Tray::items`, passive ones left out)
    Tray,
    /// The notifications' bell, with their count; opens their list
    Bell,
}

impl Segment {
    /// Its name in `sonamu.bar_layout`
    const NAMES: [(&str, Self); 7] = [
        ("tree", Self::Tree),
        ("launcher", Self::Launcher),
        ("time", Self::Time),
        ("tray", Self::Tray),
        ("bell", Self::Bell),
        ("resources", Self::Resources),
        ("hub", Self::Hub),
    ];

    fn named(name: &str) -> Result<Self, String> {
        Self::NAMES
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, segment)| *segment)
            .ok_or_else(|| {
                let names: Vec<&str> = Self::NAMES.iter().map(|(name, _)| *name).collect();
                format!("no bar segment {name} (there are {})", names.join(", "))
            })
    }
}

/// The default layout: `[left, right]`, each left to right
const DEFAULT_LAYOUT: [&[Segment]; 2] = [
    &[Segment::Tree, Segment::Launcher, Segment::Time],
    &[
        Segment::Tray,
        Segment::Bell,
        Segment::Resources,
        Segment::Hub,
    ],
];

/// Left out of a bar too narrow for all its segments, in this order (the tree's arrow stays)
const LEFT_OUT: [Segment; 6] = [
    Segment::Resources,
    Segment::Time,
    Segment::Bell,
    Segment::Tray,
    Segment::Hub,
    Segment::Launcher,
];

/// What a click on the bar does, for the root
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BarAction {
    /// The arrow chose a side view to pin, or none
    Pin(Option<SideView>),
    /// The hub's Settings row: open the settings editor
    OpenSettings,
    /// The hub's Power › Restart Sonamu
    RestartSonamu,
    /// The hub's slider: the main screen's brightness (#158)
    SetBrightness(f32),
}

/// What the root tells the bar
pub struct BarState {
    pub pinned: Option<SideView>,
}

/// A segment's popup
#[derive(Debug, Clone, Copy, PartialEq)]
enum Popup {
    /// Showing the month of this date's
    Calendar(NaiveDate),
    /// Sorted by, and its process list
    Resources(resources::Sort, ScrollList),
    /// With this section's list shown
    Hub(Option<hub::Section>, ScrollList),
    /// A tray item's menu (`Tray::menu`, read meanwhile)
    TrayMenu(ScrollList),
    /// The bell's list
    Notifications(ScrollList),
    /// `StatusBar::launcher`'s
    Launcher,
    /// The arrow's menu of side views, with the pinned one marked
    SideViews(Option<SideView>),
}
impl Popup {
    fn segment(self) -> Segment {
        match self {
            Self::Calendar(_) => Segment::Time,
            Self::Resources(..) => Segment::Resources,
            Self::Hub(..) => Segment::Hub,
            Self::TrayMenu(_) => Segment::Tray,
            Self::Notifications(_) => Segment::Bell,
            Self::Launcher => Segment::Launcher,
            Self::SideViews(_) => Segment::Tree,
        }
    }
}

/// What a mouse event did to the bar
#[derive(Default)]
pub struct BarResponse {
    /// The bar or a popup took it: the panes don't get it
    pub consumed: bool,
    pub damaged: bool,
    pub action: Option<BarAction>,
}

/// A placed segment: its text and `[left, width]`
struct Placed {
    segment: Segment,
    spans: Spans,
    span: [f32; 2],
}

/// Lines of monospace text in a popup, `compact_row_height()` apart, inside `POPUP_PAD`; columns are characters
struct Lines {
    rows: ui::Rows,
}
impl Lines {
    fn new() -> Self {
        Self {
            rows: ui::Rows::with_height(POPUP_PAD, ui::compact_row_height()),
        }
    }

    /// `spans` on line `index` from `column`
    fn text(&self, index: usize, column: usize, spans: Spans) -> UITree {
        let width = spans_width(&spans);
        self.placed(index, column, width, ui::spans(spans))
    }

    /// A text element (eg a `TextInput`'s) on line `index` from `column`, `columns` wide
    fn element(&self, index: usize, column: usize, columns: usize, text: UIElement) -> UITree {
        self.placed(index, column, columns as f32 * char_width(), text)
    }

    fn placed(&self, index: usize, column: usize, width: f32, text: UIElement) -> UITree {
        let left = POPUP_PAD + column as f32 * char_width();
        self.rows.row(
            index,
            left + width,
            None,
            vec![self.rows.text(text, left, left + width)],
        )
    }

    /// A background behind line `index`'s `columns`
    fn highlight(&self, index: usize, [from, to]: [usize; 2], color: Color) -> UITree {
        let left = POPUP_PAD + from as f32 * char_width();
        let width = (to - from) as f32 * char_width();
        UITree::leaf_styled(
            UIElement::Backgrounded(color),
            self.rows.style(index, left - 4.0, width + 8.0),
        )
    }

    /// `image` as a square icon at line `index`'s `column` (2 columns wide)
    fn icon(&self, index: usize, column: usize, image: Image) -> UITree {
        let size = font_size() * 1.1;
        let left = POPUP_PAD + column as f32 * char_width();
        let top = self.rows.top_of(index) + (self.rows.height - size) / 2.0;
        UITree::leaf_styled(
            UIElement::Image(image),
            Style::absolute([left, top], [size, size]),
        )
    }

    /// The popup's size for `lines` lines `columns` wide
    fn size(lines: usize, columns: usize) -> [f32; 2] {
        [
            columns as f32 * char_width() + 2.0 * POPUP_PAD,
            lines as f32 * ui::compact_row_height() + 2.0 * POPUP_PAD,
        ]
    }

    /// The line and column at `[x, y]` in the popup
    #[expect(clippy::cast_sign_loss, reason = "checked non-negative")]
    fn at(&self, [x, y]: [f64; 2]) -> Option<(usize, usize)> {
        let x = x - f64::from(POPUP_PAD);
        let line = self.rows.row_at(y)?;
        (x >= 0.0).then(|| (line, (x / f64::from(char_width())) as usize))
    }
}

/// The bar's own state (one bar, drawn on every screen; popups only on the active one)
pub struct StatusBar {
    popup: Option<Popup>,
    system: System,
    notifications: Notifications,
    icons: Icons,
    /// While its popup is open
    launcher: Option<Launcher>,
    /// What `tick` last saw: the clock's text and the popping up notifications
    shown: (String, Vec<u32>, bool),
    controls: Controls,
    tray: Tray,
    /// `[left, right]`, each left to right (`sonamu.bar_layout`)
    layout: [Vec<Segment>; 2],
    /// Scrolling not yet a step (eg 5% volume)
    scrolled: ui::ScrollSteps,
    /// Under the pointer
    hovered: Option<Segment>,
    /// The open popup's line and column under the pointer, for its buttons
    hovered_cell: Option<Cell>,
    /// The notification popping up under the pointer (by id), and its line and column there
    hovered_notification: Option<(u32, Cell)>,
    /// From a popup's click, for the next `BarResponse`
    action: Option<BarAction>,
    /// The hub's Power row clicked once, awaiting its second (`hub::PowerRow::confirmed`)
    confirming: Option<hub::PowerRow>,
}

/// Under the bar's right end: the notifications popping up, `GAP` apart
const POPUP_NOTIFICATION_GAP: f32 = 8.0;

impl StatusBar {
    /// Starts reading the system and serving notifications; `changed` is called (on other threads) when there's
    /// something new to show
    pub fn new(changed: impl Fn() + Send + Sync + 'static) -> Self {
        let changed: Arc<dyn Fn() + Send + Sync> = Arc::new(changed);
        let system_changed = Arc::clone(&changed);
        Self {
            popup: None,
            system: System::start(move || system_changed()),
            notifications: Notifications::start(Arc::clone(&changed)),
            controls: Controls::start(Arc::clone(&changed)),
            tray: Tray::start(Arc::clone(&changed)),
            layout: DEFAULT_LAYOUT.map(<[Segment]>::to_vec),
            scrolled: ui::ScrollSteps::default(),
            hovered: None,
            hovered_cell: None,
            hovered_notification: None,
            action: None,
            confirming: None,
            icons: Icons::start(changed),
            launcher: None,
            shown: Default::default(),
        }
    }

    /// The time as shown, eg `2026-12-25 12:00:00PM`
    fn time() -> String {
        Local::now().format("%Y-%m-%d %I:%M:%S%p").to_string()
    }

    /// The time on a narrow screen, eg `12:00PM`
    fn short_time() -> String {
        Local::now().format("%I:%M%p").to_string()
    }

    /// The bell, and room for its count's superscript
    fn bell(&self, palette: &Palette) -> Spans {
        let icon = if self.notifications.store.lock().unwrap().do_not_disturb {
            notification_list::BELL_OFF
        } else {
            notification_list::BELL
        };
        vec![(format!("{icon} "), palette.fg)]
    }

    /// The segments with their text and place, for both drawing and clicking. On a screen too narrow for all of
    /// them, the time gets shorter, then segments are left out (`LEFT_OUT`'s order).
    fn layout(&self, state: &BarState, palette: &Palette, width: f32) -> Vec<Placed> {
        let fg = palette.fg;
        // empty ones (eg a tray without items) take no room
        let spans = |segments: &[Segment], short: bool| -> Vec<(Segment, Spans)> {
            segments
                .iter()
                .map(|&segment| {
                    let spans = match segment {
                        Segment::Tree => {
                            vec![(
                                if state.pinned.is_some() { "▾" } else { "▴" }.to_string(),
                                fg,
                            )]
                        }
                        Segment::Launcher => vec![(launcher::ICON.to_string(), fg)],
                        Segment::Time if short => vec![(Self::short_time(), fg)],
                        Segment::Time => vec![(Self::time(), fg)],
                        Segment::Tray => self.tray_spans(palette),
                        Segment::Bell => self.bell(palette),
                        Segment::Resources => resources::segment(
                            &self.system.snapshot.lock().unwrap(),
                            self.system.awake_lid_closed(),
                            palette,
                        ),
                        Segment::Hub => hub::segment(&self.controls.state.lock().unwrap(), palette),
                    };
                    (segment, spans)
                })
                .filter(|(_, spans)| !spans.is_empty())
                .collect()
        };
        let fits = |sides: &[Vec<(Segment, Spans)>; 2]| {
            let used: f32 = sides
                .iter()
                .flatten()
                .map(|(_, spans)| spans_width(spans) + GAP)
                .sum();
            used + GAP <= width
        };
        let mut sides = [spans(&self.layout[0], false), spans(&self.layout[1], false)];
        if !fits(&sides) {
            sides = [spans(&self.layout[0], true), spans(&self.layout[1], true)];
        }
        for left_out in LEFT_OUT {
            if fits(&sides) {
                break;
            }
            for side in &mut sides {
                side.retain(|(segment, _)| *segment != left_out);
            }
        }
        let [left, right] = sides;
        let mut placed = Vec::new();
        let mut x = GAP;
        for (segment, spans) in left {
            let w = spans_width(&spans);
            placed.push(Placed {
                segment,
                spans,
                span: [x, w],
            });
            x += w + GAP;
        }
        let mut x = width - GAP;
        for (segment, spans) in right.into_iter().rev() {
            let w = spans_width(&spans);
            x -= w;
            placed.push(Placed {
                segment,
                spans,
                span: [x, w],
            });
            x -= GAP;
        }
        placed
    }

    /// The tray's shown items
    fn tray_items(&self) -> Vec<tray::Item> {
        let items = self.tray.items.lock().unwrap();
        items.iter().filter(|item| !item.passive).cloned().collect()
    }

    /// Room for the tray's icons: 2 columns each, 1 between
    fn tray_spans(&self, palette: &Palette) -> Spans {
        let count = self.tray_items().len();
        if count == 0 {
            return Vec::new();
        }
        vec![("   ".repeat(count - 1) + "  ", palette.fg)]
    }

    /// The tray's icons from `left`: its pixmap, else its icon by name
    fn tray_icons(&self, left: f32) -> Vec<UITree> {
        let size = font_size() * 1.1;
        let top = (height() as f32 - size) / 2.0;
        self.tray_items()
            .into_iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let image = item.pixmap.or_else(|| self.icons.get(&item.icon_name))?;
                let x = left + index as f32 * 3.0 * char_width();
                Some(
                    UITree::leaf_styled(
                        UIElement::Image(image),
                        Style::absolute([x, top], [size, size]),
                    )
                    .with_pointer(),
                )
            })
            .collect()
    }

    /// The count over the bell's top right corner, small (`left` is the bell's)
    fn bell_count(&self, palette: &Palette, left: f32) -> Option<UITree> {
        let count = self.notifications.store.lock().unwrap().list.len();
        if count == 0 {
            return None;
        }
        let text = if count > 9 {
            "9+".to_string()
        } else {
            count.to_string()
        };
        let scale = 0.55;
        let [w, h] = [text_width(&text), font_size() * 1.3];
        Some(UITree::new_styled(
            UIElement::Scaled(scale),
            Style::absolute([left + 1.5 * char_width(), 2.0], [w * scale, h * scale]),
            vec![UITree::leaf_styled(
                ui::text(text, palette.accent),
                Style::absolute([0.0, 0.0], [w, h]),
            )],
        ))
    }

    /// The bar, `width` wide, at the top of a screen, and on the active screen the open popup and the
    /// notifications popping up
    pub fn draw(
        &self,
        settings: &Settings,
        state: &BarState,
        width: f32,
        active: bool,
    ) -> Vec<UITree> {
        let height = height() as f32;
        let mut children = vec![ui::rect(
            ui::raised_bg(&settings.palette),
            [0.0, 0.0],
            [width, height],
        )];
        let rows = ui::Rows::with_height(0.0, height);
        let placed = self.layout(state, &settings.palette, width);
        for Placed {
            segment,
            spans,
            span: [left, w],
        } in &placed
        {
            // the one whose popup is open selected, the hovered one lighter, like rows elsewhere
            let background = if self.popup.map(Popup::segment) == Some(*segment) {
                Some(ui::selected_bg(&settings.palette))
            } else {
                (self.hovered == Some(*segment)).then(|| ui::raised_bg(&settings.palette))
            };
            if let Some(background) = background.filter(|_| active) {
                children.push(ui::rect(
                    background,
                    [left - GAP / 2.0 + 2.0, 4.0],
                    [w + GAP - 4.0, height - 8.0],
                ));
            }
            children.push(
                rows.text(ui::spans(spans.clone()), *left, left + w)
                    .with_pointer(),
            );
            if *segment == Segment::Bell {
                children.extend(self.bell_count(&settings.palette, *left));
            }
            if *segment == Segment::Tray {
                children.extend(self.tray_icons(*left));
            }
        }
        let mut trees = vec![UITree::new_container_styled(
            Style::absolute([0.0, 0.0], [width, height]),
            children,
        )];
        if active {
            // before locking the store: it locks it too
            let areas = self.popup_notification_areas(width);
            let store = self.notifications.store.lock().unwrap();
            for (notification, (id, area)) in store.popups().zip(areas) {
                let hover = self
                    .hovered_notification
                    .and_then(|(hovered, cell)| (hovered == id).then_some(cell));
                let items = notification_list::draw_popup(
                    notification,
                    &settings.palette,
                    &self.icons,
                    hover,
                );
                trees.push(popup_frame(
                    settings,
                    area,
                    notification_scale(width),
                    items,
                ));
            }
            drop(store);
            // not over the hub, which shows the same
            let osd = hub::osd(&self.controls.state.lock().unwrap(), &settings.palette)
                .filter(|_| !matches!(self.popup, Some(Popup::Hub(..))));
            if let Some(spans) = osd {
                // in the middle, under the bar
                let [w, h] = Lines::size(1, columns_of(&spans));
                let scale = fit(width, w);
                let [w, h] = [w * scale, h * scale];
                let area = [
                    ((width - w) / 2.0).max(0.0),
                    height + POPUP_NOTIFICATION_GAP,
                    w,
                    h,
                ];
                trees.push(popup_frame(
                    settings,
                    area,
                    scale,
                    vec![Lines::new().text(0, 0, spans)],
                ));
            }
            if let Some(popup) = self.popup {
                let area = self.popup_area(popup, &placed, width);
                trees.push(popup_frame(
                    settings,
                    area,
                    self.popup_scale(popup, width),
                    self.popup_items(settings, popup),
                ));
            }
        }
        trees
    }

    /// The notifications popping up: each one's id and `[x, y, width, height]` (`notification_scale`d), top down
    fn popup_notification_areas(&self, width: f32) -> Vec<(u32, [f32; 4])> {
        let store = self.notifications.store.lock().unwrap();
        let scale = notification_scale(width);
        let [w, _] = Lines::size(0, notification_list::COLUMNS).map(|length| length * scale);
        let mut y = height() as f32 + POPUP_NOTIFICATION_GAP;
        store
            .popups()
            .take(notification_list::POPUPS)
            .map(|notification| {
                let [_, h] = Lines::size(
                    notification_list::popup_line_count(notification),
                    notification_list::COLUMNS,
                )
                .map(|length| length * scale);
                let area = [(width - GAP - w).max(0.0), y, w, h];
                y += h + POPUP_NOTIFICATION_GAP;
                (notification.id, area)
            })
            .collect()
    }

    /// The notification popping up at `[x, y]`, and the line and column there
    fn notification_at(&self, position: [f64; 2], width: f32) -> Option<(u32, Option<Cell>)> {
        self.popup_notification_areas(width)
            .into_iter()
            .find_map(|(id, area)| {
                let local = within(area, notification_scale(width), position)?;
                Some((id, Lines::new().at(local)))
            })
    }

    /// `position` in the open popup, in its own unscaled coords
    fn in_popup(&self, placed: &[Placed], position: [f64; 2], width: f32) -> Option<[f64; 2]> {
        let popup = self.popup?;
        within(
            self.popup_area(popup, placed, width),
            self.popup_scale(popup, width),
            position,
        )
    }

    fn popup_items(&self, settings: &Settings, popup: Popup) -> Vec<UITree> {
        let hover = self.hovered_cell;
        match popup {
            Popup::Calendar(month) => calendar::draw(settings, month, hover),
            Popup::Resources(sort, list) => resources::draw(
                settings,
                &self.system.snapshot.lock().unwrap(),
                self.system.awake_lid_closed(),
                (sort, list),
                hover,
            ),
            Popup::Notifications(list) => notification_list::draw(
                settings,
                &self.notifications.store.lock().unwrap(),
                list,
                &self.icons,
                hover,
            ),
            Popup::Launcher => self
                .launcher
                .as_ref()
                .map_or_default(|launcher| launcher.draw(settings, &self.icons, hover)),
            Popup::Hub(open, list) => hub::draw(
                settings,
                &self.controls.state.lock().unwrap(),
                open,
                list,
                self.confirming,
                hover,
            ),
            Popup::TrayMenu(list) => tray::draw_menu(
                settings,
                self.tray.menu.lock().unwrap().as_ref(),
                list,
                hover,
            ),
            Popup::SideViews(pinned) => side_view_menu::draw(settings, pinned, hover),
        }
    }

    /// Its size, unscaled
    fn popup_size(&self, popup: Popup) -> [f32; 2] {
        match popup {
            Popup::Calendar(_) => calendar::size(),
            Popup::Resources(..) => resources::size(&self.system.snapshot.lock().unwrap()),
            Popup::Notifications(_) => {
                notification_list::size(&self.notifications.store.lock().unwrap())
            }
            Popup::Launcher => Launcher::size(),
            Popup::Hub(open, _) => hub::size(&self.controls.state.lock().unwrap(), open),
            Popup::TrayMenu(_) => tray::menu_size(self.tray.menu.lock().unwrap().as_ref()),
            Popup::SideViews(_) => side_view_menu::size(),
        }
    }

    /// How much it's scaled down to fit a screen `width` wide
    fn popup_scale(&self, popup: Popup, width: f32) -> f32 {
        fit(width, self.popup_size(popup)[0])
    }

    /// The popup's `[x, y, width, height]` (`popup_scale`d) on a screen `width` wide: under its segment
    fn popup_area(&self, popup: Popup, placed: &[Placed], width: f32) -> [f32; 4] {
        let scale = self.popup_scale(popup, width);
        let [w, h] = self.popup_size(popup).map(|length| length * scale);
        let [left, segment_width] = placed
            .iter()
            .find(|placed| placed.segment == popup.segment())
            .map_or([0.0; 2], |placed| placed.span);
        // left segments' popups start at their left, right ones' end at their right
        let x = if left > width / 2.0 {
            left + segment_width - w
        } else {
            left
        };
        [x.min(width - w).max(0.0), height() as f32, w, h]
    }

    fn set_popup(&mut self, popup: Option<Popup>) {
        self.popup = popup;
        self.confirming = None;
        if popup != Some(Popup::Launcher) {
            self.launcher = None;
        } else if self.launcher.is_none() {
            self.launcher = Some(Launcher::open());
        }
        self.system
            .set_want_processes(matches!(popup, Some(Popup::Resources(..))));
        self.controls
            .set_want_lists(matches!(popup, Some(Popup::Hub(..))));
        if !matches!(popup, Some(Popup::TrayMenu(_))) {
            self.tray.close_menu();
        }
    }

    /// A mouse event (in the screen's coords, `width` wide); the root passes it on unless `consumed`
    pub fn handle_mouse(
        &mut self,
        state: &BarState,
        palette: &Palette,
        event: &MouseEvent,
        width: f32,
    ) -> BarResponse {
        let placed = self.layout(state, palette, width);
        let [x, y] = event.position;
        let hovered = on_bar(y)
            .then(|| segment_at(&placed, x).map(|(segment, _)| segment))
            .flatten();
        let hover_changed = hovered != self.hovered;
        self.hovered = hovered;
        let mut response = self.mouse(state, &placed, event, width);
        // after: the popup may have changed
        let cell = self
            .in_popup(&placed, [x, y], width)
            .and_then(|local| Lines::new().at(local));
        let notification = self
            .notification_at([x, y], width)
            .and_then(|(id, cell)| Some((id, cell?)));
        let cell_changed = cell != self.hovered_cell || notification != self.hovered_notification;
        self.hovered_cell = cell;
        self.hovered_notification = notification;
        response.damaged |= hover_changed || cell_changed;
        response.action = response.action.or(self.action.take());
        response
    }

    fn mouse(
        &mut self,
        state: &BarState,
        placed: &[Placed],
        event: &MouseEvent,
        width: f32,
    ) -> BarResponse {
        let [x, y] = event.position;
        let on_bar = on_bar(y);
        if let MouseEventKind::Scroll { delta, v120, .. } = event.kind {
            return self.scroll(placed, [x, y], width, delta, v120);
        }
        let button = match event.kind {
            MouseEventKind::Button {
                button,
                pressed: true,
            } => Some(button),
            _ => None,
        };
        let pressed = button == Some(BTN_LEFT);
        let was = self.popup;
        if let Some(popup) = self.popup {
            if let Some(local) = self.in_popup(placed, [x, y], width) {
                let damaged = pressed && self.click_popup(popup, local);
                return BarResponse {
                    consumed: true,
                    damaged,
                    action: None,
                };
            }
            // a click elsewhere only closes it (on the bar it may open another)
            if pressed {
                self.set_popup(None);
                if !on_bar {
                    return BarResponse {
                        consumed: true,
                        damaged: true,
                        action: None,
                    };
                }
            }
        }
        if let Some(response) = self.mouse_on_popup_notification([x, y], width, pressed) {
            return response;
        }
        if !on_bar {
            return BarResponse::default();
        }
        let mut response = BarResponse {
            consumed: true,
            damaged: button.is_some(),
            action: None,
        };
        let Some(button) = button else {
            return response;
        };
        let Some((segment, [left, _])) = segment_at(placed, x) else {
            return response;
        };
        if segment == Segment::Tray {
            self.click_tray(button, x - f64::from(left));
            return response;
        }
        let open = |popup: Popup| (was.map(Popup::segment) != Some(segment)).then_some(popup);
        if segment == Segment::Tree && button == BTN_RIGHT {
            self.set_popup(open(Popup::SideViews(state.pinned)));
            return response;
        }
        // other buttons only on the tray and the arrow
        if button != BTN_LEFT {
            return response;
        }
        // clicking a segment again closes its popup
        match segment {
            Segment::Tree => {
                response.action = Some(BarAction::Pin(
                    state.pinned.map_or(Some(SideView::Tree), |_| None),
                ));
            }
            Segment::Time => self.set_popup(open(Popup::Calendar(Local::now().date_naive()))),
            Segment::Resources => {
                self.set_popup(open(Popup::Resources(
                    resources::Sort::default(),
                    ScrollList::default(),
                )));
            }
            Segment::Bell => self.set_popup(open(Popup::Notifications(ScrollList::default()))),
            Segment::Hub => self.set_popup(open(Popup::Hub(None, ScrollList::default()))),
            Segment::Launcher => self.set_popup(open(Popup::Launcher)),
            // handled above
            Segment::Tray => {}
        }
        response
    }

    /// A scroll at `[x, y]`: over the hub's icons it changes the volume, over the calendar its month, over the
    /// launcher, processes or notifications their list; any scroll over the bar or a popup is the bar's
    fn scroll(
        &mut self,
        placed: &[Placed],
        [x, y]: [f64; 2],
        width: f32,
        delta: [f64; 2],
        v120: Option<[i32; 2]>,
    ) -> BarResponse {
        let in_popup = self.in_popup(placed, [x, y], width).is_some();
        let on_bar = on_bar(y);
        if !on_bar && !in_popup {
            return BarResponse::default();
        }
        let steps = self.scrolled.add(delta, v120);
        let mut damaged = false;
        if steps != 0 {
            if in_popup {
                damaged = self.scroll_popup(steps);
            } else if on_bar
                && placed.iter().any(|placed| {
                    let [left, w] = placed.span.map(f64::from);
                    placed.segment == Segment::Hub && (left..left + w).contains(&x)
                })
            {
                let volume = self.controls.state.lock().unwrap().volume;
                if let Some(volume) = volume {
                    // up is louder
                    let level = (volume.level - steps as f32 * 0.05).clamp(0.0, 1.0);
                    self.controls.set_volume(level);
                    damaged = true;
                }
            }
        }
        BarResponse {
            consumed: true,
            damaged,
            action: None,
        }
    }

    /// Scrolls the open popup `steps` (positive down); whether it changed
    fn scroll_popup(&mut self, steps: i32) -> bool {
        match self.popup {
            Some(Popup::Calendar(month)) => {
                let month = if steps > 0 {
                    month.checked_add_months(chrono::Months::new(steps.unsigned_abs()))
                } else {
                    month.checked_sub_months(chrono::Months::new(steps.unsigned_abs()))
                };
                let Some(month) = month else {
                    return false;
                };
                self.popup = Some(Popup::Calendar(month));
                true
            }
            Some(Popup::Resources(sort, mut list)) => {
                let moved =
                    resources::scroll(&self.system.snapshot.lock().unwrap(), &mut list, steps);
                self.popup = Some(Popup::Resources(sort, list));
                moved
            }
            Some(Popup::Notifications(mut list)) => {
                let moved = notification_list::scroll(
                    &self.notifications.store.lock().unwrap(),
                    &mut list,
                    steps,
                );
                self.popup = Some(Popup::Notifications(list));
                moved
            }
            Some(Popup::Hub(open, mut list)) => {
                let state = self.controls.state.lock().unwrap();
                let moved = hub::scroll(&state, open, &mut list, steps);
                drop(state);
                self.popup = Some(Popup::Hub(open, list));
                moved
            }
            Some(Popup::TrayMenu(mut list)) => {
                let moved =
                    tray::scroll_menu(self.tray.menu.lock().unwrap().as_ref(), &mut list, steps);
                self.popup = Some(Popup::TrayMenu(list));
                moved
            }
            Some(Popup::Launcher) => self
                .launcher
                .as_mut()
                .is_some_and(|launcher| launcher.scroll(steps)),
            _ => false,
        }
    }

    /// A mouse event at `[x, y]` over a notification popping up (a click dismisses or activates it)
    fn mouse_on_popup_notification(
        &self,
        position: [f64; 2],
        width: f32,
        pressed: bool,
    ) -> Option<BarResponse> {
        let (id, cell) = self.notification_at(position, width)?;
        if pressed {
            let click = {
                let store = self.notifications.store.lock().unwrap();
                let notification = store.popups().find(|n| n.id == id);
                notification
                    .zip(cell)
                    .and_then(|(n, cell)| notification_list::click_popup(n, cell))
            };
            if let Some(click) = click {
                self.apply_notification_click(click);
            }
        }
        Some(BarResponse {
            consumed: true,
            damaged: pressed,
            action: None,
        })
    }

    /// A click `x` px into the tray: left activates (opens the menu of one that is only a menu), middle
    /// secondary-activates, right opens the menu
    #[expect(clippy::cast_sign_loss, reason = "an icon's index")]
    fn click_tray(&mut self, button: u32, x: f64) {
        let index = (x.max(0.0) / f64::from(3.0 * char_width())) as usize;
        let Some(item) = self.tray_items().into_iter().nth(index) else {
            return;
        };
        let for_menu = button == BTN_RIGHT || (button == BTN_LEFT && item.item_is_menu);
        if for_menu && item.menu.is_some() {
            // first: closing forgets the menu read before (another item's)
            self.set_popup(None);
            self.tray.open_menu(&item);
            self.set_popup(Some(Popup::TrayMenu(ScrollList::default())));
        } else if button == BTN_LEFT {
            self.tray.activate(&item);
        } else if button == BTN_MIDDLE {
            self.tray.secondary_activate(&item);
        }
    }

    fn apply_notification_click(&self, click: notification_list::Click) {
        match click {
            notification_list::Click::Activate(id) => self.notifications.activate(id),
            notification_list::Click::Action(id, key) => self.notifications.invoke(id, key),
            notification_list::Click::Dismiss(id) => {
                self.notifications.close(id, CloseReason::Dismissed);
            }
            notification_list::Click::ClearAll => self.notifications.clear(),
            notification_list::Click::DoNotDisturb => self.notifications.toggle_do_not_disturb(),
        }
    }

    /// A click at `[x, y]` in the popup; whether it changed
    fn click_popup(&mut self, popup: Popup, position: [f64; 2]) -> bool {
        let Some(cell) = Lines::new().at(position) else {
            return false;
        };
        let popup = match popup {
            Popup::Calendar(month) => calendar::click(month, cell).map(Popup::Calendar),
            Popup::Resources(sort, list) => {
                // not matched on directly: the lock would be held through `set_profile`'s
                let click = resources::click(&self.system.snapshot.lock().unwrap(), sort, cell);
                match click {
                    Some(resources::Click::Sort(sort)) => Some(Popup::Resources(sort, list)),
                    Some(resources::Click::Profile(profile)) => {
                        self.system.set_profile(profile);
                        return true;
                    }
                    Some(resources::Click::AwakeLidClosed) => {
                        self.system.toggle_awake_lid_closed();
                        return true;
                    }
                    None => None,
                }
            }
            Popup::Notifications(list) => {
                let click =
                    notification_list::click(&self.notifications.store.lock().unwrap(), list, cell);
                let Some(click) = click else {
                    return false;
                };
                self.apply_notification_click(click);
                return true;
            }
            Popup::TrayMenu(list) => {
                let id = tray::menu_click(self.tray.menu.lock().unwrap().as_ref(), list, cell);
                let Some(id) = id else {
                    return false;
                };
                self.tray.click_menu(id);
                self.set_popup(None);
                return true;
            }
            Popup::Hub(open, list) => {
                // not matched on directly: the lock would be held through the actions'
                let click = hub::click(&self.controls.state.lock().unwrap(), open, list, cell);
                let Some(click) = click else {
                    return false;
                };
                self.apply_hub_click(click);
                return true;
            }
            Popup::SideViews(_) => {
                let Some(view) = side_view_menu::click(cell) else {
                    return false;
                };
                self.action = Some(BarAction::Pin(Some(view)));
                self.set_popup(None);
                return true;
            }
            Popup::Launcher => {
                let x = position[0] as f32;
                let clicked = (self.launcher.as_mut()).map(|launcher| launcher.click(cell.0, x));
                return match clicked {
                    Some(launcher::KeyResult::Close) => {
                        self.set_popup(None);
                        true
                    }
                    Some(launcher::KeyResult::Changed) => true,
                    Some(launcher::KeyResult::Ignored) | None => false,
                };
            }
        };
        if let Some(popup) = popup {
            self.set_popup(Some(popup));
        }
        popup.is_some()
    }

    fn apply_hub_click(&mut self, click: hub::Click) {
        // any other click forgets it
        let confirming = self.confirming.take();
        let controls = &self.controls;
        match click {
            hub::Click::Open(section) => {
                self.set_popup(Some(Popup::Hub(section, ScrollList::default())));
            }
            hub::Click::ToggleWifi => controls.toggle_wifi(),
            hub::Click::ConnectWifi(ssid) => controls.connect_wifi(ssid),
            hub::Click::ToggleBluetooth => controls.toggle_bluetooth(),
            hub::Click::ToggleDevice(device) => controls.toggle_device(&device),
            hub::Click::ToggleMute => controls.toggle_mute(),
            hub::Click::Volume(level) => controls.set_volume(level),
            hub::Click::Output(id) => controls.set_default_sink(id),
            hub::Click::Brightness(level) => {
                controls.state.lock().unwrap().brightness = Some(level);
                self.action = Some(BarAction::SetBrightness(level));
            }
            hub::Click::Settings => {
                self.action = Some(BarAction::OpenSettings);
                self.set_popup(None);
            }
            hub::Click::Power(row) if row.confirmed() && confirming != Some(row) => {
                self.confirming = Some(row);
            }
            hub::Click::Power(row) => {
                match row {
                    hub::PowerRow::RestartSonamu => self.action = Some(BarAction::RestartSonamu),
                    hub::PowerRow::Machine(power) => power.run(),
                }
                self.set_popup(None);
            }
        }
    }

    /// A monitor's brightness changed (`StandardEvent::Brightness`): the slider is the main screen's (`main`)
    pub fn brightness_changed(&self, screen: String, level: f32, main: bool, osd: bool) {
        let mut state = self.controls.state.lock().unwrap();
        if main {
            state.brightness = Some(level);
        }
        if osd {
            state.shown_brightness = Some((screen, level));
            state.osd = Some((controls::Osd::Brightness, std::time::Instant::now()));
        }
    }

    /// Sets the segments by name, `left` and `right` each left to right (`sonamu.bar_layout`)
    pub fn set_layout(&mut self, left: &[String], right: &[String]) -> Result<(), String> {
        let named = |names: &[String]| -> Result<Vec<Segment>, String> {
            names.iter().map(|name| Segment::named(name)).collect()
        };
        self.layout = [named(left)?, named(right)?];
        // its segment may be gone
        self.set_popup(None);
        Ok(())
    }

    /// Where it takes the pointer on a screen `width` wide besides its row: the open popup and the notifications
    /// popping up
    pub fn popup_areas(&self, state: &BarState, palette: &Palette, width: f32) -> Vec<[f32; 4]> {
        let mut areas: Vec<[f32; 4]> = self
            .popup_notification_areas(width)
            .into_iter()
            .map(|(_, area)| area)
            .collect();
        if let Some(popup) = self.popup {
            let placed = self.layout(state, palette, width);
            areas.push(self.popup_area(popup, &placed, width));
        }
        areas
    }

    pub fn has_popup(&self) -> bool {
        self.popup.is_some()
    }

    pub fn close_popup(&mut self) {
        self.set_popup(None);
    }

    /// The `launcher` keybind: opens the app launcher, or closes it
    pub fn toggle_launcher(&mut self) {
        self.set_popup(self.launcher.is_none().then_some(Popup::Launcher));
    }

    /// Whether keys go to the bar (the launcher's search), not the focused applet
    pub fn wants_keys(&self) -> bool {
        self.launcher.is_some()
    }

    /// A pressed key while `wants_keys`; whether it changed anything
    pub fn handle_key(&mut self, key: KeySymbol, modifiers: KeyModifiers) -> bool {
        let Some(launcher) = &mut self.launcher else {
            return false;
        };
        match launcher.key(key, modifiers) {
            launcher::KeyResult::Changed => true,
            launcher::KeyResult::Close => {
                self.set_popup(None);
                true
            }
            launcher::KeyResult::Ignored => false,
        }
    }

    /// Whether what changes by itself (the clock's second, which notifications pop up, the OSD going away) changed
    /// since the last call, for the root's timer. The system readings are drawn with the clock's seconds.
    pub fn tick(&mut self) -> bool {
        let popups = self
            .notifications
            .store
            .lock()
            .unwrap()
            .popups()
            .map(|n| n.id)
            .collect();
        let osd = hub::osd(&self.controls.state.lock().unwrap(), &Palette::default()).is_some();
        let shown = (Self::time(), popups, osd);
        let changed = shown != self.shown;
        self.shown = shown;
        changed
    }
}

/// Whether `y` (in a screen's coords) is on its bar's row; not above the screen (eg a press on the screen above)
fn on_bar(y: f64) -> bool {
    (0.0..f64::from(height())).contains(&y)
}

/// `position` in a popup at `area` (`[x, y, width, height]`, drawn `scale`d), in its own unscaled coords; `None`
/// outside it
fn within([ax, ay, aw, ah]: [f32; 4], scale: f32, [x, y]: [f64; 2]) -> Option<[f64; 2]> {
    let [ax, ay, aw, ah, scale] = [ax, ay, aw, ah, scale].map(f64::from);
    ((ax..ax + aw).contains(&x) && (ay..ay + ah).contains(&y))
        .then(|| [(x - ax) / scale, (y - ay) / scale])
}

/// The segment at `x` on the bar, and its `[left, width]`; half the gap around each is its too
fn segment_at(placed: &[Placed], x: f64) -> Option<(Segment, [f32; 2])> {
    placed
        .iter()
        .find(|placed| {
            let [left, w] = placed.span;
            (f64::from(left - GAP / 2.0)..f64::from(left + w + GAP / 2.0)).contains(&x)
        })
        .map(|placed| (placed.segment, placed.span))
}

/// Serves `interface` at `path` on the session bus, then asks for `name` queued: if another server (eg DMS) has it, the
/// bus hands it over once that one leaves. Nobody can take it over from Sonamu.
fn serve_queued(
    name: &'static str,
    path: &'static str,
    interface: impl zbus::object_server::Interface,
) -> zbus::Result<zbus::Connection> {
    use zbus::fdo::{RequestNameFlags, RequestNameReply};
    zbus::block_on(async {
        let connection = zbus::connection::Builder::session()
            .serve_at(path, interface)
            .build()
            .await?;
        let reply = connection
            .request_name_with_flags(name, RequestNameFlags::empty())
            .await?;
        if reply == RequestNameReply::InQueue {
            log::warn!("{name} is taken (eg by DMS): Sonamu gets it once that one leaves");
        }
        Ok(connection)
    })
}

/// How much a popup `w` wide is scaled down to fit a screen `width` wide (1: it fits)
fn fit(width: f32, w: f32) -> f32 {
    (width / w).min(1.0)
}

/// How much the notifications popping up are scaled down on a screen `width` wide
fn notification_scale(width: f32) -> f32 {
    fit(width, Lines::size(0, notification_list::COLUMNS)[0])
}

/// A popup's background and frame at `[x, y, width, height]` around `items`, which are drawn `scale`d
fn popup_frame(
    settings: &Settings,
    [x, y, w, h]: [f32; 4],
    scale: f32,
    items: Vec<UITree>,
) -> UITree {
    let frame = |position, size| {
        UITree::new_styled(
            UIElement::Backgrounded(ui::popup_bg(&settings.palette)),
            Style::absolute(position, size),
            vec![ui::frame(
                ui::guide(&settings.palette),
                0.0,
                1.0,
                Style::full_size(),
                items,
            )],
        )
    };
    if scale >= 1.0 {
        return frame([x, y], [w, h]);
    }
    UITree::new_styled(
        UIElement::Scaled(scale),
        Style::absolute([x, y], [w, h]),
        vec![frame([0.0, 0.0], [w / scale, h / scale])],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn above_the_screen_is_not_on_the_bar() {
        assert!(on_bar(0.0));
        assert!(on_bar(f64::from(height()) - 1.0));
        assert!(!on_bar(f64::from(height())));
        // a press on the screen above the active one, in the active one's coords
        assert!(!on_bar(-500.0));
    }

    #[test]
    fn positions_in_a_scaled_popup_are_its_own() {
        let area = [100.0, 20.0, 50.0, 40.0];
        assert_eq!(within(area, 0.5, [110.0, 30.0]), Some([20.0, 20.0]));
        assert_eq!(within(area, 1.0, [100.0, 20.0]), Some([0.0, 0.0]));
        assert_eq!(within(area, 1.0, [150.0, 30.0]), None);
        assert_eq!(within(area, 1.0, [99.0, 30.0]), None);
        // a popup on a screen without width
        assert_eq!(within([0.0, 20.0, 0.0, 0.0], 0.0, [0.0, 20.0]), None);
    }

    #[test]
    fn cut_text_is_one_line() {
        assert_eq!(cut("one\ntwo", 10), "one two");
        assert_eq!(cut("one\ntwo three", 6), "one t…");
        assert_eq!(cut("fits", 4), "fits");
        assert_eq!(cut("", 0), "");
    }
}
