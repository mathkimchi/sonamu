//! A page of Sonamu's own Chromium (#163): its app window under a url bar, one node per page, so the tree is the tab
//! list. Chromium is driven over the DevTools protocol (`chromium`).

mod chromium;

use chromium::{Listener, Page, PageEvent};
use sonamu_common::{
    command::{self, CommandResult, Signature, Value},
    sap::{
        packets::{
            AwaitedWl, NewWlSurface, OpenApplet, StandardEvent, StandardRequest, WlSurfaceEvent,
            WlSurfaceId, WlSurfaceRequest,
        },
        session::SavedApplet,
    },
    settings::{Palette, Settings},
    utils::tree::world_tree::WorldTree,
};
use sonamu_sttk::{
    nodular_applet::{
        AppletContext, AppletSpawner, AppletSpawnerTrait, NodeRequest, NodularAppletInitializer,
        StandardApplet,
    },
    standard_keybinds::{BROWSER_SPAWNER, handle_standard_keybinds, standard_keybind},
    ui::{self, PAD, Rows, fields::Edit, fields::TextInput, row_height},
};
use sonamu_ui::{
    display_units::{DisplayContainerSize, ToPx},
    ui_element::{Style, UIElement, UITree},
    ui_event::{KeySymbol, MouseEvent, MouseEventKind, UIEvent},
};
use std::sync::mpsc::{Receiver, Sender, channel};

const COMMANDS: [Signature; 6] = [
    Signature {
        name: "url",
        params: "",
        returns: "string",
        effect: command::Effect::Read,
        doc: "the page's url",
    },
    Signature {
        name: "navigate",
        params: "url: string",
        returns: "nil",
        effect: command::Effect::Modify,
        doc: "go to a url (no scheme: https)",
    },
    Signature {
        name: "back",
        params: "",
        returns: "nil",
        effect: command::Effect::Modify,
        doc: "go back in its history",
    },
    Signature {
        name: "forward",
        params: "",
        returns: "nil",
        effect: command::Effect::Modify,
        doc: "go forward in its history",
    },
    Signature {
        name: "reload",
        params: "",
        returns: "nil",
        effect: command::Effect::Modify,
        doc: "load the page again",
    },
    Signature {
        name: "url_bar",
        params: "",
        returns: "nil",
        effect: command::Effect::Modify,
        doc: "type in its url bar (Super+L)",
    },
];

/// The url bar's buttons, left to right (Nerd Font icons)
const BUTTONS: [(char, Button); 3] = [
    ('\u{f060}', Button::Back),
    ('\u{f061}', Button::Forward),
    ('\u{f021}', Button::Reload),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Back,
    Forward,
    Reload,
}

/// Its app window, once Chromium mapped it
struct Surface {
    id: WlSurfaceId,
    requests: calloop::channel::Sender<(WlSurfaceId, WlSurfaceRequest)>,
}

pub struct BrowserApplet {
    hook: AppletContext,
    /// None until a url is entered, or if Chromium couldn't start
    page: Option<Page>,
    events: Receiver<PageEvent>,
    /// For the page's `Listener`
    sender: Sender<PageEvent>,
    surface: Option<Surface>,
    url: String,
    title: String,
    loading: bool,
    /// Typing in the url bar: the keys come here, not to the page
    editing: Option<TextInput>,
    /// The url bar's text is as it opened: the first typed char replaces it, Backspace clears it (like a browser's
    /// selected url)
    untouched: bool,
    /// Why there's no page
    error: Option<String>,
    hovered: Option<usize>,
    size: DisplayContainerSize,
    palette: Palette,
}

impl BrowserApplet {
    /// `url`: opened at once; none: the url bar takes the keys
    fn new(url: Option<String>, hook: AppletContext) -> Self {
        let (sender, events) = channel();
        let mut applet = Self {
            hook,
            page: None,
            events,
            sender,
            surface: None,
            url: String::new(),
            title: String::new(),
            loading: false,
            editing: None,
            untouched: false,
            error: None,
            hovered: None,
            size: DisplayContainerSize::new(0, 0),
            palette: Palette::default(),
        };
        match url {
            Some(url) => applet.navigate(&url),
            None => applet.set_editing(true),
        }
        applet
    }

    #[must_use]
    pub fn get_applet_spawner() -> AppletSpawner {
        struct Spawner;
        impl AppletSpawnerTrait for Spawner {
            fn create_initializer(&self, args: &[&str]) -> Option<NodularAppletInitializer> {
                let url = args.first().map(|url| (*url).to_owned());
                Some(NodularAppletInitializer::new(move |hook| {
                    Box::new(BrowserApplet::new(url, hook))
                }))
            }

            fn commands(&self) -> &'static [Signature] {
                &COMMANDS
            }

            fn duplicate(&self) -> AppletSpawner {
                Box::new(Self)
            }
        }
        Box::new(Spawner)
    }

    /// Goes to what was typed, opening the page first if there's none
    fn navigate(&mut self, typed: &str) {
        let url = to_url(typed);
        if url.is_empty() {
            return;
        }
        self.url.clone_from(&url);
        if let Some(page) = &self.page {
            page.navigate(url);
        } else {
            let listener = Listener {
                events: self.sender.clone(),
                waker: self.hook.waker(),
            };
            match Page::open(url, listener) {
                Ok(page) => {
                    self.page = Some(page);
                    self.error = None;
                }
                Err(err) => self.error = Some(format!("Can't start Chromium: {err}")),
            }
        }
        self.hook.damage_treeview();
        self.hook.damage_window();
    }

    fn set_editing(&mut self, editing: bool) {
        self.editing = editing.then(|| TextInput::new(self.url.clone()));
        self.untouched = editing;
        self.send_keys();
        self.hook.damage_window();
    }

    /// The page's window has the keys unless the url bar does
    fn send_keys(&self) {
        let surface = self
            .surface
            .as_ref()
            .filter(|_| self.editing.is_none())
            .map(|surface| surface.id);
        self.hook
            .request(StandardRequest::WlKeyboardFocus(surface).into());
    }

    fn to_surface(&self, request: WlSurfaceRequest) {
        if let Some(surface) = &self.surface {
            // the compositor may be gone while shutting down
            let _ = surface.requests.send((surface.id, request));
        }
    }

    /// The page's size: the applet's under the url bar
    fn page_size(&self) -> DisplayContainerSize {
        DisplayContainerSize::new(
            self.size.width,
            self.size.height.saturating_sub(row_height().to_px()),
        )
    }

    fn press(&mut self, button: Button) {
        let Some(page) = &self.page else {
            return;
        };
        match button {
            Button::Back => page.back(),
            Button::Forward => page.forward(),
            Button::Reload => page.reload(),
        }
    }

    fn handle_key(&mut self, ui_event: &UIEvent) {
        let &UIEvent::Key {
            symbol: Some(symbol),
            modifiers,
            pressed: true,
            ..
        } = ui_event
        else {
            return;
        };
        if standard_keybind(ui_event).is_some_and(|keybind| keybind.name == "url_bar") {
            self.set_editing(true);
            return;
        }
        if handle_standard_keybinds(ui_event, &self.hook) {
            return;
        }
        let Some(editing) = &mut self.editing else {
            return;
        };
        if std::mem::take(&mut self.untouched)
            && matches!(symbol, KeySymbol::Backspace | KeySymbol::Char(_))
            && !(modifiers.ctrl || modifiers.alt || modifiers.logo)
        {
            editing.text.clear();
        }
        match editing.handle_key(symbol, modifiers) {
            Edit::Commit => {
                let typed = editing.text.clone();
                self.navigate(&typed);
                // no page: it couldn't start, and the bar shows why
                if self.page.is_some() {
                    self.set_editing(false);
                }
            }
            Edit::Cancel if self.page.is_some() => self.set_editing(false),
            Edit::Changed | Edit::Ignored | Edit::Cancel => self.hook.damage_window(),
        }
    }

    fn handle_mouse(&mut self, mut mouse_event: MouseEvent) {
        let [x, y] = mouse_event.position;
        let bar = f64::from(row_height());
        if y >= bar {
            if matches!(
                mouse_event.kind,
                MouseEventKind::Button { pressed: true, .. }
            ) && self.editing.is_some()
                && self.page.is_some()
            {
                self.set_editing(false);
            }
            self.set_hovered(None);
            mouse_event.position = [x, y - bar];
            self.to_surface(WlSurfaceRequest::Mouse(mouse_event));
            return;
        }
        let button = button_at(x);
        self.set_hovered(button);
        if let MouseEventKind::Button {
            button: ui::BTN_LEFT,
            pressed: true,
        } = mouse_event.kind
        {
            match button {
                Some(index) => self.press(BUTTONS[index].1),
                None => self.set_editing(true),
            }
        }
    }

    fn set_hovered(&mut self, hovered: Option<usize>) {
        if hovered != self.hovered {
            self.hovered = hovered;
            self.hook.damage_window();
        }
    }

    fn render_bar(&self, width: f32) -> UITree {
        let rows = Rows::new(0.0);
        let mut parts: Vec<UITree> = BUTTONS
            .iter()
            .enumerate()
            .map(|(index, &(icon, button))| {
                let left = button_width() * index as f32;
                let color = if button == Button::Reload && self.loading {
                    self.palette.accent
                } else {
                    self.palette.fg
                };
                let background =
                    (self.hovered == Some(index)).then(|| ui::raised_bg(&self.palette));
                UITree::new_styled(
                    background.map_or(UIElement::Nothing, UIElement::Backgrounded),
                    rows.style(0, left, button_width()),
                    vec![rows.text(
                        ui::text(icon.to_string(), color),
                        (button_width() - 2.0 * ui::char_width()) / 2.0,
                        button_width(),
                    )],
                )
            })
            .collect();
        let field = match &self.editing {
            Some(editing) if self.untouched => {
                ui::text(ui::one_line(&editing.text), self.palette.accent)
            }
            Some(editing) => {
                let columns = (width - PAD - url_left()) / ui::char_width();
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "a column count"
                )]
                editing.element_within(true, &self.palette, columns.max(0.0) as usize)
            }
            None if self.url.is_empty() => ui::text("Type a url (Super+L)", self.palette.inactive),
            None => ui::text(ui::one_line(&self.url), self.palette.fg),
        };
        parts.push(rows.text(field, url_left(), width - PAD));
        let background = if self.editing.is_some() {
            ui::selected_bg(&self.palette)
        } else {
            ui::panel_bg(&self.palette)
        };
        rows.row(0, width, Some(background), parts)
    }
}

impl StandardApplet for BrowserApplet {
    fn command(&mut self, name: &str, args: Vec<Value>) -> CommandResult {
        match (name, args.as_slice()) {
            ("url", []) => return Ok(Value::String(self.url.clone())),
            ("navigate", [Value::String(url)]) => self.navigate(url),
            ("back", []) => self.press(Button::Back),
            ("forward", []) => self.press(Button::Forward),
            ("reload", []) => self.press(Button::Reload),
            ("url_bar", []) => self.set_editing(true),
            _ => return Err(command::unknown(name)),
        }
        Ok(Value::Nil)
    }

    fn handle_standard_event(&mut self, standard_event: StandardEvent) {
        match standard_event {
            StandardEvent::UIEvent(UIEvent::WindowResized(size)) => {
                self.size = size;
                self.to_surface(WlSurfaceRequest::Resize(self.page_size()));
                self.hook.damage_window();
            }
            StandardEvent::UIEvent(UIEvent::Mouse(mouse_event)) => self.handle_mouse(mouse_event),
            StandardEvent::UIEvent(ui_event @ UIEvent::Key { .. }) => self.handle_key(&ui_event),
            _ => {}
        }
    }

    fn handle_wl_surface_event(&mut self, event: WlSurfaceEvent) {
        match event {
            WlSurfaceEvent::Focus => self.hook.request(NodeRequest::FocusSelf),
            // eg the page closed itself (`window.close()`) or Chromium exited
            WlSurfaceEvent::Destroyed => self.hook.close(),
            // an app window's title is its page's
            WlSurfaceEvent::Title(title) => {
                self.title = title;
                self.hook.damage_treeview();
            }
        }
    }

    /// Its window: matched by its app id, which names the page (`Page::app_id`)
    fn awaiting_wl(&self) -> Vec<AwaitedWl> {
        match (&self.page, &self.surface) {
            // no client's pid is 0, so only the app id matches
            (Some(page), None) => vec![AwaitedWl {
                pid: 0,
                app_id: Some(page.app_id()),
            }],
            _ => Vec::new(),
        }
    }

    fn take_wl_surface(&mut self, surface: NewWlSurface) -> Result<(), Box<NewWlSurface>> {
        let ours = self.surface.is_none()
            && self
                .page
                .as_ref()
                .is_some_and(|page| surface.app_id.as_deref() == Some(page.app_id().as_str()));
        if !ours {
            return Err(Box::new(surface));
        }
        self.hook.listen_wl_surface(surface.wl_event_queue);
        self.surface = Some(Surface {
            id: surface.surface_id,
            requests: surface.wl_request_queue,
        });
        self.to_surface(WlSurfaceRequest::Resize(self.page_size()));
        self.send_keys();
        self.hook.damage_treeview();
        self.hook.damage_window();
        Ok(())
    }

    /// The page's events
    fn wake(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                PageEvent::Url(url) => {
                    self.url = url;
                    self.hook.damage_treeview();
                }
                PageEvent::Loading(loading) => self.loading = loading,
                // a new tab is a new page beside this one
                PageEvent::OpenPage(url) => {
                    self.hook.request(NodeRequest::OpenSibling(OpenApplet {
                        applet: BROWSER_SPAWNER.to_owned(),
                        args: vec![url],
                    }))
                }
            }
            self.hook.damage_window();
        }
    }

    fn settings_changed(&mut self, settings: &Settings) {
        self.palette = settings.palette.clone();
        // the bar is a row tall, which the font size sets
        self.to_surface(WlSurfaceRequest::Resize(self.page_size()));
    }

    fn get_window_standard_applet(&self, container_size: DisplayContainerSize) -> UITree {
        let [width, height] = [container_size.width as f32, container_size.height as f32];
        let bar = row_height();
        let body = match (&self.surface, &self.error) {
            (Some(surface), _) => UITree::leaf_styled(
                UIElement::Subsurface(surface.id.as_u64()),
                Style::full_size(),
            ),
            (None, error) => {
                let note = error.as_deref().unwrap_or(if self.page.is_some() {
                    "Opening…"
                } else {
                    "Enter opens the page"
                });
                UITree::new_styled(
                    UIElement::Backgrounded(ui::bg(&self.palette)),
                    Style::full_size(),
                    vec![Rows::new(0.0).text(ui::text(note, self.palette.inactive), PAD, width)],
                )
            }
        };
        UITree::new_styled(
            UIElement::Nothing,
            Style::full_size(),
            vec![
                self.render_bar(width),
                UITree::new_styled(
                    UIElement::Nothing,
                    Style::absolute([0.0, bar], [width, (height - bar).max(0.0)]),
                    vec![body],
                ),
            ],
        )
    }

    fn get_treeview(&self) -> WorldTree<String> {
        let label = [&self.title, &self.url]
            .into_iter()
            .find(|text| !text.is_empty())
            .map_or_else(|| "Browser".to_owned(), |text| ui::one_line(text));
        WorldTree::Base(label)
    }

    /// Its url, opened again on restore
    fn save(&self) -> Option<SavedApplet> {
        Some(SavedApplet::Spawner {
            name: BROWSER_SPAWNER.to_owned(),
            args: (!self.url.is_empty())
                .then(|| self.url.clone())
                .into_iter()
                .collect(),
            inner: None,
        })
    }
}

/// A url bar button's width: an icon (2 columns) and room around it
fn button_width() -> f32 {
    ui::char_width() * 4.0
}

/// Where the url starts
fn url_left() -> f32 {
    button_width() * BUTTONS.len() as f32 + PAD / 2.0
}

/// The button at `x` in the url bar
fn button_at(x: f64) -> Option<usize> {
    let index = (x / f64::from(button_width())).floor();
    #[expect(clippy::cast_sign_loss, reason = "checked non-negative")]
    (index >= 0.0 && index < BUTTONS.len() as f64).then_some(index as usize)
}

/// What was typed as a url: as is with a scheme, a path as a file, else https
fn to_url(typed: &str) -> String {
    let typed = typed.trim();
    if typed.is_empty()
        || typed.contains("://")
        || typed.starts_with("about:")
        || typed.starts_with("data:")
    {
        typed.to_owned()
    } else if typed.starts_with('/') {
        format!("file://{typed}")
    } else {
        format!("https://{typed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_urls() {
        assert_eq!(to_url(" example.com/a "), "https://example.com/a");
        assert_eq!(to_url("http://localhost:8000"), "http://localhost:8000");
        assert_eq!(to_url("/tmp/a.html"), "file:///tmp/a.html");
        assert_eq!(to_url("data:text/html,hi"), "data:text/html,hi");
        assert_eq!(to_url("about:blank"), "about:blank");
        assert_eq!(to_url("  "), "");
    }

    #[test]
    fn buttons_by_position() {
        assert_eq!(button_at(-1.0), None);
        assert_eq!(button_at(0.0), Some(0));
        assert_eq!(button_at(f64::from(button_width()) * 2.5), Some(2));
        assert_eq!(button_at(f64::from(url_left())), None);
    }
}
