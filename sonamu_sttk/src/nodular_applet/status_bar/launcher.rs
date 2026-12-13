//! The app launcher's popup: a search line over the matching apps; typing filters, Up/Down select, the wheel
//! scrolls, Enter or a click starts one

use super::{
    Lines,
    desktop::{self, App},
    widgets::{Button, Cell, ScrollList, label_color},
};
use crate::{
    command_hub::program_command,
    icons::Icons,
    standard_keybinds::terminal,
    ui::{
        self,
        fields::{Edit, TextInput},
    },
};
use sonamu_common::settings::Settings;
use sonamu_ui::{
    ui_element::UITree,
    ui_event::{KeyModifiers, KeySymbol},
};

pub const ICON: &str = "\u{f003b}";
const SEARCH: &str = "\u{f0349}";
/// Apps shown at once
const SHOWN: usize = 12;
const COLUMNS: usize = 36;
/// Where an app's name starts, after its icon
const NAME_COLUMN: usize = 3;

pub struct Launcher {
    query: TextInput,
    /// In the matches
    selected: usize,
    list: ScrollList,
    apps: Vec<App>,
}

pub enum KeyResult {
    Changed,
    Close,
    Ignored,
}

impl Launcher {
    /// Reads the apps
    pub fn open() -> Self {
        Self {
            query: TextInput::new(String::new()),
            selected: 0,
            list: ScrollList::default(),
            apps: desktop::apps(),
        }
    }

    /// The apps matching the query, best first
    fn matches(&self) -> Vec<&App> {
        let mut matches: Vec<(u32, &App)> = self
            .apps
            .iter()
            .filter_map(|app| Some((desktop::score(&app.name, &self.query.text)?, app)))
            .collect();
        // stable: by name within a score
        matches.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        matches.into_iter().map(|(_, app)| app).collect()
    }

    pub fn size() -> [f32; 2] {
        Lines::size(1 + SHOWN, COLUMNS)
    }

    pub fn draw(&self, settings: &Settings, icons: &Icons, hover: Option<Cell>) -> Vec<UITree> {
        let palette = &settings.palette;
        let lines = Lines::new();
        let mut items = vec![
            lines.highlight(0, [0, COLUMNS], ui::raised_bg(palette)),
            lines.text(0, 0, vec![(format!("{SEARCH} "), palette.inactive)]),
            lines
                .element(
                    0,
                    NAME_COLUMN,
                    COLUMNS - NAME_COLUMN,
                    ui::styled(self.query.spans(true, palette, COLUMNS - NAME_COLUMN)),
                )
                .with_text_cursor(),
        ];
        let matches = self.matches();
        if matches.is_empty() {
            items.push(lines.text(1, 0, vec![("No apps".to_string(), palette.inactive)]));
        }
        for (line, index) in (1..).zip(self.list.visible(matches.len(), SHOWN)) {
            let app = matches[index];
            let on = index == self.selected;
            let name = super::cut(&app.name, COLUMNS - NAME_COLUMN);
            items.extend(Button::row(line, COLUMNS).draw(
                &lines,
                palette,
                vec![(format!("   {name}"), label_color(palette, on))],
                on,
                hover,
            ));
            if let Some(icon) = icons.get(&app.icon) {
                items.push(lines.icon(line, 0, icon));
            }
        }
        items.extend(
            self.list
                .bar(&lines, [1, COLUMNS, 1], matches.len(), SHOWN, palette),
        );
        items
    }

    pub fn key(&mut self, key: KeySymbol, modifiers: KeyModifiers) -> KeyResult {
        let count = self.matches().len();
        match key {
            KeySymbol::Escape => return KeyResult::Close,
            KeySymbol::Enter => {
                if let Some(app) = self.matches().get(self.selected) {
                    launch(app);
                }
                return KeyResult::Close;
            }
            KeySymbol::ArrowKeyDown | KeySymbol::ArrowKeyUp => {
                let down = matches!(key, KeySymbol::ArrowKeyDown);
                self.selected = ui::step(Some(self.selected), down, count).unwrap_or(0);
                self.list.show(self.selected, SHOWN);
            }
            _ => match self.query.handle_key(key, modifiers) {
                Edit::Changed => {
                    self.selected = 0;
                    self.list.reset();
                }
                Edit::Moved => {}
                Edit::Commit | Edit::Cancel | Edit::Ignored => return KeyResult::Ignored,
            },
        }
        KeyResult::Changed
    }

    /// Scrolls the apps `steps` (positive down); whether they moved
    pub fn scroll(&mut self, steps: i32) -> bool {
        let count = self.matches().len();
        self.list.scroll(steps, count, SHOWN)
    }

    /// Starts the app on `line`; whether there was one
    /// A click on `line`, `x` px into the popup: in the search, puts its cursor there; on an app, starts it
    pub fn click(&mut self, line: usize, x: f32) -> KeyResult {
        if line == 0 {
            let left = ui::POPUP_PAD + NAME_COLUMN as f32 * ui::char_width();
            self.query.click(x - left, COLUMNS - NAME_COLUMN);
            return KeyResult::Changed;
        }
        let matches = self.matches();
        let Some(index) = self.list.item_at(line, 1, matches.len(), SHOWN) else {
            return KeyResult::Ignored;
        };
        launch(matches[index]);
        KeyResult::Close
    }
}

/// Starts it like any program Sonamu runs (its window is placed like a new one); in the terminal if it asks
fn launch(app: &App) {
    let mut argv = app.exec.clone();
    if app.terminal {
        argv.splice(0..0, [terminal(), "-e".to_string()]);
    }
    let Some((program, args)) = argv.split_first() else {
        return;
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(err) = sonamu_common::spawn_reaped(&mut program_command(program, &args)) {
        log::warn!("Couldn't start {}: {err}", app.name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str) -> App {
        App {
            name: name.to_string(),
            icon: String::new(),
            exec: vec!["true".to_string()],
            terminal: false,
        }
    }

    #[test]
    fn typing_filters_and_arrows_select() {
        let mut launcher = Launcher {
            query: TextInput::new(String::new()),
            selected: 0,
            list: ScrollList::default(),
            apps: ["Files", "Firefox", "Foot", "Thunderbird"]
                .map(app)
                .to_vec(),
        };
        for c in "fo".chars() {
            launcher.key(KeySymbol::Char(c), KeyModifiers::NONE);
        }
        let names = |launcher: &Launcher| -> Vec<String> {
            launcher
                .matches()
                .iter()
                .map(|app| app.name.clone())
                .collect()
        };
        // a prefix first, then letters in order
        assert_eq!(names(&launcher), ["Foot", "Firefox"]);
        launcher.key(KeySymbol::ArrowKeyDown, KeyModifiers::NONE);
        launcher.key(KeySymbol::ArrowKeyDown, KeyModifiers::NONE);
        assert_eq!(launcher.selected, 1);
        launcher.key(KeySymbol::Backspace, KeyModifiers::NONE);
        assert_eq!(launcher.selected, 0);
        assert_eq!(names(&launcher).len(), 3);
        assert!(matches!(
            launcher.key(KeySymbol::Escape, KeyModifiers::NONE),
            KeyResult::Close
        ));
    }
}
