use crate::{
    msg_socket::MsgSocket, pluck_place::PluckPlace, smithay::SmithayState, ui_handle::UIHandle,
    wallpaper::Wallpaper,
};
use calloop::{EventLoop, LoopHandle, LoopSignal};
use sonamu_common::clipboard::{self, Request};
use sonamu_common::{
    msg,
    sap::{
        client_handle::ClientHandle,
        detached::DetachedTree,
        packets::{BarInput, BarRequest, StandardEvent, StandardRequest, StateKind, WlSurfaceId},
        raw_client_initializer::RawClientInitializer,
    },
    settings::{Action, Keybind},
};
use sonamu_ui::{
    PointerGrab,
    display_units::{DisplayAreaPx, DisplayContainerSize},
    profile::{self, Profile},
    ui_element::{PrimitiveScene, SceneLayout, Style, UIElement, UITree},
    ui_event::{KeyModifiers, KeySymbol, MouseEvent, MouseEventKind, PinchPhase, UIEvent},
    winit_backend::{ScreenArea, layout::Placement},
};

/// The Singularity Applet Runner (SAR) is kind of just a wrapper around the Singularity UI.
/// The reason I want to abstract the UI is to make the recursive applet runners easier.
///
/// Using Singularity UI requires the user to be active,
/// but using Applet Runner is passive.
pub struct AppletRunner {
    pub(crate) ui_handle: UIHandle,
    pub(crate) root_client: ClientHandle,
    /// The status bar, beside the root like a layer surface (eg dms' bar): its row is kept free atop each screen
    pub(crate) bar_client: ClientHandle,
    /// Where the bar takes input, from it
    bar_input: BarInput,
    /// The pointer was in the bar's region at the last mouse event (so it gets one more, to clear its hover)
    pointer_on_bar: bool,
    /// A button went down outside the bar and is still held (eg a treeview drag): the bar gets nothing until release
    held_outside_bar: bool,

    pub(crate) smithay_state: SmithayState,

    window_size: DisplayContainerSize,
    /// The monitors' areas in the window, if the display has several
    pub(crate) display_screens: Option<Vec<ScreenArea>>,
    /// `SmithayState::screens`' names
    pub(crate) screen_names: Vec<String>,
    /// Each monitor's (#158)
    pub(crate) brightness: crate::brightness::Brightness,
    /// Setting `displays` as last sent to the display
    displays: Option<Vec<(String, Placement)>>,
    /// Set by damage; the redraw happens once per event loop iteration
    pub(crate) needs_redraw: bool,
    /// `redraw_ui`'s timings (`SONAMU_PROFILE`)
    profile: Profile,
    /// The setting `wallpaper` (`battery_wallpaper` on battery), drawn under everything
    wallpaper: Wallpaper,
    /// As the wallpaper was last picked
    on_battery: bool,
    /// The bar asked for a restart (`BarRequest::Restart`): `run` starts Sonamu again once the root quits
    restart: bool,
    /// What the display was last asked to do with the pointer
    pointer_grab: PointerGrab,
    /// Stops `run` once the display closes
    pub(crate) loop_signal: LoopSignal,

    /// Taken out of the root's tree by a pluck, until it's placed
    pub(crate) plucked: Option<DetachedTree>,
    pub(crate) pluck_place: PluckPlace,
    /// In window px, for drawing what's plucked under the pointer
    pub(crate) pointer_position: [f64; 2],
    /// Super is held (Super+drag moves floating toplevels)
    pub(crate) super_held: bool,
    /// Whether the applets act on a key. Other keys go straight to the focused wl client
    is_keybind: fn(&UIEvent) -> bool,
    /// Whether the current pinch goes to the root, no wl surface being under the pointer when it began
    pinch_to_root: bool,
    /// How much the whole window is magnified around the pointer (Ctrl+Super+scroll, like KDE's zoom); 1: off
    magnification: f32,
    /// The last content and size laid out, reused while they're unchanged (eg a client's new buffer)
    layout: Option<(UITree, DisplayContainerSize, SceneLayout)>,
    /// The root's and the bar's last published trees, fetched when `*_damaged`
    root_surface: UITree,
    bar_surface: UITree,
    root_damaged: bool,
    bar_damaged: bool,
    /// Set while `lock_command` runs, so asking again doesn't start another
    locker_running: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Told once locked, so logind lets the machine sleep (`logind::watch`)
    logind_locked: Option<std::sync::mpsc::Sender<()>>,
}
impl AppletRunner {
    fn new(
        event_loop: &LoopHandle<'static, Self>,
        loop_signal: LoopSignal,
        root_applet_initializer: Box<dyn RawClientInitializer>,
        bar_initializer: Box<dyn RawClientInitializer<BarRequest>>,
        is_keybind: fn(&UIEvent) -> bool,
        mut smithay_state: SmithayState,
        on_tty: bool,
    ) -> Self {
        let root_client = ClientHandle::spawn_new_client(
            root_applet_initializer,
            event_loop,
            |request, runner: &mut Self| runner.handle_client_request(request),
        );
        let bar_client = ClientHandle::spawn_new_client(
            bar_initializer,
            event_loop,
            |request, runner: &mut Self| runner.handle_bar_request(request),
        );

        let ui_handle = UIHandle::init_ui(PrimitiveScene::new_empty(), event_loop, on_tty);
        smithay_state.init_dmabuf(&ui_handle.device);
        Self {
            ui_handle,
            smithay_state,
            root_client,
            bar_client,
            bar_input: BarInput::default(),
            pointer_on_bar: false,
            held_outside_bar: false,
            // idk if there's a way to actually get this
            window_size: DisplayContainerSize {
                width: 100,
                height: 100,
            },
            display_screens: None,
            screen_names: Vec::new(),
            brightness: crate::brightness::Brightness::default(),
            displays: None,
            needs_redraw: true,
            profile: Profile::new("runner"),
            wallpaper: Wallpaper::new(),
            on_battery: false,
            restart: false,
            pointer_grab: PointerGrab::None,
            loop_signal,
            plucked: None,
            pluck_place: PluckPlace::Idle,
            pointer_position: [0.0, 0.0],
            super_held: false,
            is_keybind,
            pinch_to_root: false,
            magnification: 1.0,
            layout: None,
            root_surface: UITree::leaf(UIElement::Nothing),
            bar_surface: UITree::leaf(UIElement::Nothing),
            root_damaged: true,
            bar_damaged: true,
            locker_running: std::sync::Arc::default(),
            logind_locked: None,
        }
    }

    /// Grabs the pointer while the wl surface under it has an active pointer constraint
    fn update_pointer_grab(&mut self) {
        let grab = self.smithay_state.pointer_grab();
        if grab != self.pointer_grab {
            // a lock ended, so put the pointer where the client asked
            if self.pointer_grab == PointerGrab::Locked
                && let Some(position) = self.smithay_state.lock_end_position.take()
            {
                self.ui_handle.warp_pointer(position);
            }
            self.pointer_grab = grab;
            self.ui_handle.set_pointer_grab(grab);
        }
    }

    /// Blocks until end.
    ///
    /// Runs on the monitor directly (as the actual compositor) when there's no display server to open a window in
    /// (no `WAYLAND_DISPLAY` or `DISPLAY`), or when `SONAMU_BACKEND=tty`; `SONAMU_BACKEND=winit` forces a window.
    /// `is_keybind`: whether the applets act on a key, rather than a focused wl client.
    /// `bar_initializer`: the status bar, run beside the root (`BarRequest`)
    pub fn run(
        root_applet_initializer: Box<dyn RawClientInitializer>,
        bar_initializer: Box<dyn RawClientInitializer<BarRequest>>,
        is_keybind: fn(&UIEvent) -> bool,
    ) {
        let on_tty = match std::env::var("SONAMU_BACKEND").as_deref() {
            Ok("tty") => true,
            Ok("winit") => false,
            _ => {
                std::env::var_os("WAYLAND_DISPLAY").is_none()
                    && std::env::var_os("DISPLAY").is_none()
            }
        };
        let mut event_loop = EventLoop::try_new().unwrap();

        let smithay_state = SmithayState::new(&event_loop.handle());
        // For applets that launch wl clients (they set `WAYLAND_DISPLAY` to it).
        // Not `WAYLAND_DISPLAY` itself: Mesa's Vulkan device selection would connect here
        // before this loop runs, and wait forever (and in a window, winit connects to it).
        // For `sonamu-msg` (eg as the default file manager), in the clients' env
        let msg_socket = MsgSocket::bind(msg::socket_path(&smithay_state.socket_name))
            .inspect_err(|err| eprintln!("Failed to open the message socket: {err}"))
            .ok();
        // SAFETY: the only threads yet (the settings' watcher, the battery's) read the env through std, which locks
        // it; the display, root and applet threads start below
        unsafe {
            std::env::set_var(
                sonamu_common::WAYLAND_DISPLAY_ENV,
                &smithay_state.socket_name,
            );
            if let Some(msg_socket) = &msg_socket {
                std::env::set_var(msg::SOCKET_ENV, msg_socket.path());
            }
        }
        sonamu_common::ON_TTY.store(on_tty, std::sync::atomic::Ordering::Relaxed);
        if on_tty {
            Self::export_session_env(&smithay_state.socket_name);
            // Under `sonamu.service` (`assets/sonamu-session`): starts `graphical-session.target`, now that its
            // services can reach us. Unset so launched programs don't notify in our name.
            // SAFETY: as above, the display, root and applet threads start below
            if let Err(err) =
                unsafe { sd_notify::notify_and_unset_env(&[sd_notify::NotifyState::Ready]) }
            {
                eprintln!("Failed to notify systemd: {err}");
            }
        }
        Self::run_startup();

        let mut runner = Self::new(
            &event_loop.handle(),
            event_loop.get_signal(),
            root_applet_initializer,
            bar_initializer,
            is_keybind,
            smithay_state,
            on_tty,
        );
        if let Some(msg_socket) = msg_socket {
            msg_socket.insert(&event_loop.handle());
        }
        if on_tty {
            let (lock, lock_requests) = calloop::channel::channel();
            event_loop
                .handle()
                .insert_source(lock_requests, |event, (), runner| {
                    if let calloop::channel::Event::Msg(()) = event {
                        runner.lock_session();
                    }
                })
                .unwrap();
            runner.logind_locked = Some(crate::logind::watch(lock));
        }
        runner.sync_displays();
        runner.follow_wallpaper(&event_loop.handle());
        // native applets' paste and copy (`sonamu_common::clipboard`)
        let (clipboard, clipboard_requests) = calloop::channel::channel();
        event_loop
            .handle()
            .insert_source(clipboard_requests, |event, (), runner| match event {
                calloop::channel::Event::Msg(Request::Paste(fd, target)) => {
                    runner.smithay_state.write_clipboard(&fd, target);
                }
                calloop::channel::Event::Msg(Request::Copy(text, target)) => {
                    runner.smithay_state.set_clipboard(text, target);
                }
                calloop::channel::Event::Closed => {}
            })
            .unwrap();
        clipboard::serve(clipboard);

        event_loop
            .run(None, &mut runner, |runner| {
                // Run after each batch of events, so multiple damages become one redraw
                if std::mem::take(&mut runner.needs_redraw) {
                    runner.redraw_ui();
                }
                // constraints change on client requests and pointer focus changes
                runner.update_pointer_grab();
                // events sent outside client dispatch (eg frame callbacks after a present)
                // only reach clients once flushed
                runner.smithay_state.flush_clients();
            })
            .unwrap();
        if runner.restart {
            drop(runner);
            drop(event_loop);
            restart();
        }
    }

    /// Keeps the wallpaper in sync with the setting, and redraws a shader one at its frame rate (not under a
    /// fullscreen toplevel, which covers it)
    fn follow_wallpaper(&mut self, handle: &LoopHandle<'static, Self>) {
        self.sync_wallpaper();
        let (settings_tx, settings_rx) = calloop::channel::channel();
        sonamu_common::settings::subscribe(settings_tx);
        handle
            .insert_source(settings_rx, |_, (), runner| {
                runner.sync_wallpaper();
                runner.sync_displays();
            })
            .unwrap();
        handle
            .insert_source(calloop::timer::Timer::immediate(), |_, (), runner| {
                if crate::battery::on_battery() != runner.on_battery {
                    runner.sync_wallpaper();
                }
                runner.wallpaper.reload_changed(&runner.ui_handle.device);
                let interval = runner.wallpaper.frame_interval();
                if interval.is_some() && runner.smithay_state.fullscreen().is_none() {
                    runner.wallpaper.next_frame();
                    runner.needs_redraw = true;
                }
                // an idle check for a changed shader file otherwise
                calloop::timer::TimeoutAction::ToDuration(
                    interval.unwrap_or(std::time::Duration::from_secs(1)),
                )
            })
            .unwrap();
    }

    /// Tells the display where the monitors go: as wlr-output-management clients set, else setting `displays`.
    /// A `displays` change drops the clients' (like niri).
    pub(crate) fn sync_displays(&mut self) {
        let displays: Vec<(String, Placement)> = sonamu_common::settings::get()
            .displays
            .iter()
            .map(|(name, &display)| (name.clone(), display.into()))
            .collect();
        let management = &mut self.smithay_state.output_management;
        if self.displays.as_ref().is_some_and(|old| *old != displays) {
            management.overrides.clear();
        }
        let layout = management
            .overrides
            .iter()
            .chain(&displays)
            .cloned()
            .collect();
        self.displays = Some(displays);
        self.ui_handle.set_display_layout(layout);
    }

    /// Draws the wallpaper the settings give for now (plugged in or on battery)
    fn sync_wallpaper(&mut self) {
        self.on_battery = crate::battery::on_battery();
        let settings = sonamu_common::settings::get();
        self.wallpaper.update(
            settings.wallpaper_now(self.on_battery),
            &self.ui_handle.device,
        );
        self.needs_redraw = true;
    }

    /// For services D-Bus starts, eg xdg-desktop-portal-wlr (screen sharing) connects here
    /// and xdg-desktop-portal reads `sonamu-portals.conf` (see `assets/portal`).
    /// Only as the actual compositor, since in a window it would take over the host's session.
    fn export_session_env(socket_name: &std::ffi::OsStr) {
        let mut wayland_display = std::ffi::OsString::from("WAYLAND_DISPLAY=");
        wayland_display.push(socket_name);
        let result = std::process::Command::new("dbus-update-activation-environment")
            .arg("--systemd")
            .arg(wayland_display)
            .arg("XDG_CURRENT_DESKTOP=sonamu")
            // so programs D-Bus starts can reach `sonamu-msg`'s socket
            .arg(msg::SOCKET_ENV)
            // the settings' `env` too (eg to prefer Wayland)
            .args(
                sonamu_common::settings::get()
                    .env
                    .iter()
                    .map(|(name, value)| format!("{name}={value}")),
            )
            .status();
        if !result.as_ref().is_ok_and(std::process::ExitStatus::success) {
            eprintln!("Failed to export the session env, so portals may not work: {result:?}");
        }
    }

    /// Runs the `startup` commands from the settings here (eg dms: the bar, launcher, etc)
    fn run_startup() {
        for startup in &sonamu_common::settings::get().startup {
            let result = sonamu_common::spawn_reaped(sonamu_common::connect_wl_client(
                std::process::Command::new("sh").arg("-c").arg(startup),
            ));
            if let Err(err) = result {
                eprintln!("Failed to run {startup:?}: {err}");
            }
        }
    }

    /// Runs `lock_command` (#180), unless locked or it's running; the locker locks through ext-session-lock
    pub(crate) fn lock_session(&mut self) {
        use std::sync::atomic::Ordering;
        if self.smithay_state.is_locked() {
            self.session_locked();
            return;
        }
        if self.locker_running.swap(true, Ordering::Relaxed) {
            return;
        }
        let command = sonamu_common::settings::get().lock_command.clone();
        let spawned = sonamu_common::connect_wl_client(
            std::process::Command::new("sh").arg("-c").arg(&command),
        )
        .spawn();
        match spawned {
            Ok(mut child) => {
                let running = self.locker_running.clone();
                std::thread::spawn(move || {
                    let _ = child.wait();
                    running.store(false, Ordering::Relaxed);
                });
            }
            Err(err) => {
                self.locker_running.store(false, Ordering::Relaxed);
                eprintln!("Failed to run {command:?}: {err}");
            }
        }
    }

    /// The screens are locked (a lock confirmed, or already locked)
    pub(crate) fn session_locked(&self) {
        if let Some(logind) = &self.logind_locked {
            let _ = logind.send(());
        }
    }

    /// Tells the root its size (the whole window), and the screens in it
    pub(crate) fn send_content_size(&mut self) {
        self.root_client
            .send_event(StandardEvent::UIEvent(UIEvent::WindowResized(
                self.window_size,
            )));
        self.send_screens();
    }

    /// The monitors, else the window split into `SONAMU_SCREENS` side by side (to try several in a window).
    /// On a tty, none until the monitors' first `Screens`: a stand-in output replaced at once would close its
    /// layer surfaces, and confuse clients bound to it (eg xwayland-satellite, started first)
    pub(crate) fn update_screens(&mut self) {
        if self.display_screens.is_none()
            && sonamu_common::ON_TTY.load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let screens = self.display_screens.clone().unwrap_or_else(|| {
            let count = std::env::var("SONAMU_SCREENS")
                .ok()
                .and_then(|count| count.parse().ok())
                .unwrap_or(1u32)
                .max(1);
            let DisplayContainerSize { width, height } = self.window_size;
            (0..count)
                .map(|index| {
                    let x = width * index / count;
                    ScreenArea {
                        name: format!("window-{index}"),
                        rect: [x, 0, width * (index + 1) / count - x, height],
                    }
                })
                .collect()
        });
        self.smithay_state.screens = screens.iter().map(|screen| screen.rect).collect();
        self.screen_names = screens.into_iter().map(|screen| screen.name).collect();
        self.smithay_state.sync_outputs(&self.screen_names);
        self.smithay_state.arrange_layers();
        self.smithay_state.resize_fullscreen();
        self.smithay_state.configure_lock_surfaces();
    }

    /// Tells the bar the screens' areas less their outputs' layer surfaces' exclusive zones;
    /// and the root, less the bar's row atop each
    fn send_screens(&mut self) {
        let content_areas = self.smithay_state.content_areas();
        let mut screens: Vec<ScreenArea> = self
            .smithay_state
            .screens
            .iter()
            .zip(&self.screen_names)
            .enumerate()
            .map(|(index, (&rect, name))| ScreenArea {
                name: name.clone(),
                rect: content_areas.get(index).copied().unwrap_or(rect),
            })
            .collect();
        // none before the first `WindowResized`
        if screens.is_empty() {
            return;
        }
        self.bar_client
            .send_event(StandardEvent::Screens(screens.clone()));
        let bar = self.bar_input.height;
        for ScreenArea {
            rect: [_, y, _, height],
            ..
        } in &mut screens
        {
            let taken = bar.min(*height);
            *y += taken;
            *height -= taken;
        }
        self.root_client.send_event(StandardEvent::Screens(screens));
    }

    fn handle_bar_request(&mut self, request: BarRequest) {
        match request {
            BarRequest::Standard(StandardRequest::Damage(StateKind::Surface)) => {
                self.bar_damaged = true;
                self.needs_redraw = true;
            }
            BarRequest::Standard(request) => {
                eprintln!("The status bar sent {request:?}, which it has no use for");
            }
            BarRequest::Input(input) => {
                let resized = input.height != self.bar_input.height;
                self.bar_input = input;
                if resized {
                    self.send_screens();
                }
            }
            BarRequest::PinSideView(view) => {
                self.root_client
                    .send_event(StandardEvent::PinSideView(view));
            }
            BarRequest::ActivateScreen(index) => {
                self.root_client
                    .send_event(StandardEvent::ActivateScreen(index));
            }
            BarRequest::Open(open) => self.root_client.send_event(StandardEvent::Open(open)),
            BarRequest::SetBrightness(level) => self.set_main_brightness(level),
            BarRequest::Lock => self.lock_session(),
            BarRequest::Restart => {
                self.restart = true;
                // the root saves the session, then quits
                self.root_client.send_event(StandardEvent::CloseRequest {
                    with_children: false,
                });
            }
        }
    }

    /// Whether the bar is drawn: not under a fullscreen toplevel on the only screen
    fn bar_shown(&self) -> bool {
        self.smithay_state.fullscreen().is_none() || self.smithay_state.screens.len() > 1
    }

    /// Gives the bar a mouse event in its region (and a press anywhere while its popup is open, which closes it);
    /// whether it took it. Like a layer surface's, its region comes from the bar (`BarInput`).
    fn bar_mouse(&mut self, event: &MouseEvent) -> bool {
        match event.kind {
            MouseEventKind::Button { pressed: false, .. } if self.held_outside_bar => {
                self.held_outside_bar = false;
                return false;
            }
            _ if self.held_outside_bar || !self.bar_shown() => return false,
            _ => {}
        }
        let [x, y] = event.position;
        let in_region = self.bar_input.areas.iter().any(|&[ax, ay, aw, ah]| {
            let [ax, ay, aw, ah] = [ax, ay, aw, ah].map(f64::from);
            (ax..ax + aw).contains(&x) && (ay..ay + ah).contains(&y)
        }) && !(self.smithay_state.fullscreen().is_some()
            && self.on_fullscreen_screen(event.position));
        let pressed = matches!(event.kind, MouseEventKind::Button { pressed: true, .. });
        let took = in_region || (pressed && self.bar_input.popup);
        // once more as it leaves, to clear its hover
        if took || self.pointer_on_bar {
            self.bar_client
                .send_event(StandardEvent::UIEvent(UIEvent::Mouse(*event)));
        }
        // the root sees it leave (it's above the root's screens), so its hover clears
        if in_region && !self.pointer_on_bar {
            let left = MouseEvent {
                kind: MouseEventKind::Motion,
                ..*event
            };
            self.root_client
                .send_event(StandardEvent::UIEvent(UIEvent::Mouse(left)));
        }
        self.pointer_on_bar = in_region;
        if pressed && !took {
            self.held_outside_bar = true;
        }
        took
    }

    /// Gives the bar keys while it wants them all (eg its launcher's search; not Super+Esc, the buffer line's), and a
    /// bare Esc while its popup is open (not in buffer mode); whether it took the key
    fn bar_key(&mut self, event: &UIEvent) -> bool {
        let UIEvent::Key {
            symbol,
            modifiers,
            pressed,
            ..
        } = *event
        else {
            return false;
        };
        let esc = matches!(symbol, Some(KeySymbol::Escape));
        let took = if self.bar_input.keys {
            !(esc && modifiers.logo)
        } else {
            pressed
                && esc
                && modifiers == KeyModifiers::NONE
                && self.bar_input.popup
                && !sonamu_common::BUFFER_MODE.load(std::sync::atomic::Ordering::Relaxed)
        };
        if took {
            self.bar_client.send_event(StandardEvent::UIEvent(*event));
        }
        took
    }

    /// Tracks `super_held`
    fn track_super(&mut self, event: &UIEvent) {
        if let &UIEvent::Key {
            raw_keycode,
            pressed,
            modifiers,
            ..
        } = event
        {
            // evdev KEY_LEFTMETA, KEY_RIGHTMETA
            self.super_held = if matches!(raw_keycode, 125 | 126) {
                pressed
            } else {
                modifiers.logo
            };
        }
    }

    /// A keybind to one of the runner's commands (`pluck_place`, `brightness`); whether it was one
    fn runner_keybind(&mut self, event: &UIEvent) -> bool {
        let UIEvent::Key { modifiers, .. } = *event else {
            return false;
        };
        if sonamu_common::capturing() {
            return false;
        }
        match sonamu_common::settings::keybind_command(event, modifiers) {
            Some((command, _)) if command == "pluck_place" => self.toggle_pluck_place(),
            Some((command, args)) if command == "brightness" => {
                let step = args.first().and_then(serde_json::Value::as_i64);
                self.step_brightness(step.unwrap_or_default());
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn handle_ui_event(&mut self, mut event: UIEvent) {
        self.track_super(&event);
        if let UIEvent::Key {
            raw_keycode,
            pressed: false,
            ..
        } = event
        {
            // evdev -> xkb
            self.release_wl_key(raw_keycode + 8);
        }

        if let UIEvent::WindowResized(screen_size) = event {
            self.window_size = screen_size;
            self.update_screens();
            self.send_content_size();
            self.needs_redraw = true;
            return;
        }

        if self.smithay_state.is_locked() {
            self.locked_input(&event);
            return;
        }

        // pinches go straight to the wl client under the pointer (#152), else to the root (eg its zoom-out view);
        // decided when they begin
        if let UIEvent::Pinch(phase) = event {
            if matches!(phase, PinchPhase::Begin { .. }) {
                self.pinch_to_root = self.smithay_state.live_pointer_focus().is_none();
            }
            if !self.pinch_to_root {
                self.pinch(phase);
                return;
            }
        }

        if let UIEvent::Mouse(mouse_event) = &mut event {
            let last_position = std::mem::replace(&mut self.pointer_position, mouse_event.position);
            if self.floating_drag_mouse(mouse_event, last_position) {
                return;
            }
            // what's plucked follows the pointer, and so does the magnified view
            if self.plucked.is_some() || self.magnification > 1.0 {
                self.needs_redraw = true;
            }
            if let MouseEventKind::Scroll {
                delta: [_, y],
                ctrl: true,
                logo: true,
                ..
            } = mouse_event.kind
            {
                self.magnify(y);
                return;
            }
            // layer surfaces are above (or beside) the root
            // a click on the fullscreen toplevel's screen while another screen has the keyboard goes to the root,
            // which makes that screen active (#60)
            let activates = matches!(
                mouse_event.kind,
                MouseEventKind::Button { pressed: true, .. }
            ) && self.smithay_state.fullscreen().is_some()
                && self.smithay_state.wl_target != self.smithay_state.fullscreen()
                && self.on_fullscreen_screen(mouse_event.position);
            if self.layer_mouse(mouse_event) || (!activates && self.fullscreen_mouse(*mouse_event))
            {
                return;
            }
            // over the root, like a top layer surface
            if self.bar_mouse(mouse_event) {
                return;
            }
        }

        // a layer surface with the keyboard (eg a launcher) gets the keys
        if let UIEvent::Key {
            raw_keycode,
            pressed: true,
            ..
        } = event
            && self.layer_key_press(raw_keycode)
        {
            return;
        }
        if self.bar_key(&event) {
            return;
        }

        // a wl client has the keyboard, so the applet capturing isn't focused
        if sonamu_common::capturing() && self.smithay_state.wl_target.is_some() {
            sonamu_common::end_capture();
        }
        if self.runner_keybind(&event) {
            return;
        }

        if run_binding(&event) {
            return;
        }

        // like other compositors, keys for a focused wl client go straight to it, so its
        // presses and releases stay in order (#56); keybinds still go through the applets
        if let UIEvent::Key {
            raw_keycode,
            pressed: true,
            ..
        } = event
            && self.smithay_state.wl_target.is_some()
            && !(self.is_keybind)(&event)
        {
            // evdev -> xkb
            self.press_wl_key(raw_keycode + 8);
            return;
        }

        self.root_client.send_event(StandardEvent::UIEvent(event));
    }

    /// TODO: take in client id
    pub(crate) fn handle_client_request(&mut self, request: StandardRequest) {
        match request {
            StandardRequest::Damage(StateKind::Surface) => {
                self.root_damaged = true;
                self.needs_redraw = true;
            }
            // the root draws its treeview into its surface
            StandardRequest::Damage(StateKind::Treeview) => {}
            StandardRequest::Quit => self.ui_handle.quit(),
            StandardRequest::SavedBrightness(saved) => self.saved_brightness(saved),
            StandardRequest::WlKeyboardFocus(surface_id) => self.focus_wl_keyboard(surface_id),
            StandardRequest::Plucked(plucked) => self.plucked(plucked),
            StandardRequest::Placed(given_back) => self.placed(given_back),
            StandardRequest::RequestPluck(path) => self.pluck(Some(path)),
            StandardRequest::RequestPlace(path, position) => self.request_place(path, position),
            StandardRequest::GetSettings => {
                self.root_client
                    .send_event(StandardEvent::SettingsChanged(Box::new(
                        sonamu_common::settings::Settings::clone(&sonamu_common::settings::get()),
                    )))
            }
            StandardRequest::BarState(state) => {
                self.bar_client.send_event(StandardEvent::BarState(state));
            }
            StandardRequest::BarCommand { name, args, reply } => self
                .bar_client
                .send_event(StandardEvent::Command { name, args, reply }),
        }
    }

    /// Ctrl+Super+scroll: up magnifies, down shrinks back to 1 (off)
    fn magnify(&mut self, scrolled: f64) {
        // a wheel notch (15 px) scales by 1.2, as KDE's zoom does; at most 100x, as KDE
        let factor = (-scrolled * 1.2_f64.ln() / 15.0).exp() as f32;
        self.magnification = (self.magnification * factor).clamp(1.0, 100.0);
        self.needs_redraw = true;
    }

    /// `content` magnified around the pointer, which stays over the same spot (KDE's proportional tracking):
    /// sweeping the pointer across the window pans across all of it, and input needs no mapping
    fn magnified(&self, content: UITree) -> UITree {
        let scale = self.magnification;
        let size = [
            self.window_size.width as f32,
            self.window_size.height as f32,
        ];
        // `Scaled` scales from its top-left, so shift the content to keep the pointer's spot
        let [x, y] = self
            .pointer_position
            .map(|p| p as f32 * (1.0 / scale - 1.0));
        UITree::new_styled(
            UIElement::Scaled(scale),
            Style::absolute([0.0, 0.0], size),
            vec![UITree::new_container_styled(
                Style::absolute([x, y], size),
                vec![content],
            )],
        )
    }

    /// Undoes `magnified` on a drawn area
    fn unmagnified(
        &self,
        DisplayAreaPx([[left, top], [right, bot]]): DisplayAreaPx,
    ) -> DisplayAreaPx {
        let [px, py] = self.pointer_position.map(|p| p as f32);
        let x = |x: i32| px + (x as f32 - px) / self.magnification;
        let y = |y: i32| py + (y as f32 - py) / self.magnification;
        DisplayAreaPx::from_f32(x(left), y(top), x(right), y(bot))
    }

    fn redraw_ui(&mut self) {
        let start = profile::start();
        // fetched (and acked) only once published
        if std::mem::take(&mut self.root_damaged) {
            self.root_surface = self
                .profile
                .time("fetch", || self.root_client.get_surface());
            self.layout = None;
        }
        if std::mem::take(&mut self.bar_damaged) {
            self.bar_surface = self.profile.time("fetch", || self.bar_client.get_surface());
            self.layout = None;
        }
        // laid out again only if changed, compared without the root's and bar's (big) trees
        let placeholder = || UITree::leaf(UIElement::Nothing);
        let key = self.content(placeholder(), placeholder());
        if self
            .layout
            .as_ref()
            .is_none_or(|(laid_out, size, _)| *size != self.window_size || *laid_out != key)
        {
            let layout_start = profile::start();
            let content = self.content(self.root_surface.clone(), self.bar_surface.clone());
            let layout = SceneLayout::new(&content, self.window_size);
            self.profile.add_since("layout", layout_start);
            self.layout = Some((key, self.window_size, layout));
        }
        let (_, _, layout) = self.layout.as_ref().expect("laid out above");
        let fill = profile::start();
        let mut scene = layout.fill(|surface_id| {
            // NOTE: currently only handles subsurfaces being the wl surfaces
            let wl_surface_id = WlSurfaceId::from_u64(surface_id);
            self.smithay_state
                .get_wl_surface_as_element(
                    wl_surface_id,
                    &self.ui_handle.device,
                    &self.ui_handle.queue,
                )
                .unwrap_or_else(|| {
                    UITree::leaf(UIElement::Backgrounded(sonamu_ui::color::Color::RED))
                })
        });
        // where the tiles are laid out, which the pointer's position is in
        let tile_areas: Vec<_> = scene
            .subsurface_areas
            .iter()
            .map(|&(surface_id, area)| (WlSurfaceId::from_u64(surface_id), self.unmagnified(area)))
            .collect();
        self.smithay_state.set_tile_areas(tile_areas.into_iter());
        self.profile.add_since("fill", fill);
        scene.cursor_scale = self.magnification;
        self.ui_handle.set_ui_content(scene);
        self.smithay_state.lock_drawn();
        self.profile.add_since("redraw", start);
        self.profile.frame_done();
        let screens = self.smithay_state.capture_screens();
        if !screens.is_empty() {
            self.ui_handle.capture(screens);
        }
    }

    /// Everything drawn, with `root` and `bar` as the root's and the bar's trees
    fn content(&mut self, root: UITree, bar: UITree) -> UITree {
        if self.smithay_state.is_locked() {
            return self
                .smithay_state
                .lock_elements(&self.ui_handle.device, &self.ui_handle.queue);
        }
        // background and bottom layers, the root's content in the area left by the exclusive zones
        // (or a fullscreen toplevel over the whole window instead of them),
        // then top (unless fullscreen) and overlay layers, floating toplevels, then what's plucked
        // other screens still show the root
        let mut layers =
            if self.smithay_state.fullscreen().is_some() && self.smithay_state.screens.len() <= 1 {
                Vec::new()
            } else {
                let size = [self.window_size.width, self.window_size.height];
                let full_window = || Style::absolute([0.0, 0.0], size.map(|side| side as f32));
                let mut layers: Vec<UITree> = self
                    .wallpaper
                    .element(size, &self.ui_handle.device, &self.ui_handle.queue)
                    .into_iter()
                    .collect();
                layers.extend(self.smithay_state.layer_surface_elements(
                    true,
                    &self.ui_handle.device,
                    &self.ui_handle.queue,
                ));
                // over the whole window; its screens leave the exclusive zones free
                layers.push(UITree::new_container_styled(full_window(), vec![root]));
                // over the root, under top layers (like one): it draws itself atop each screen
                layers.push(UITree::new_container_styled(full_window(), vec![bar]));
                layers
            };
        if let (Some(surface_id), Some([x, y, width, height])) = (
            self.smithay_state.fullscreen(),
            self.smithay_state.fullscreen_screen(),
        ) {
            layers.push(UITree::leaf_styled(
                UIElement::Subsurface(surface_id.as_u64()),
                Style::absolute([x as f32, y as f32], [width as f32, height as f32]),
            ));
        }
        layers.extend(self.smithay_state.layer_surface_elements(
            false,
            &self.ui_handle.device,
            &self.ui_handle.queue,
        ));
        // floating toplevels (#148) over all of them
        layers.extend(
            self.smithay_state
                .floating_elements(&self.ui_handle.device, &self.ui_handle.queue),
        );
        layers.extend(self.plucked_ghost());
        let content = UITree::new_container(layers);
        if self.magnification > 1.0 {
            self.magnified(content)
        } else {
            content
        }
    }
}

/// Replaces this process with Sonamu started again as it was (by `argv[0]`, so a rebuilt binary is picked up)
fn restart() {
    use std::os::unix::process::CommandExt;
    let mut args = std::env::args_os();
    let Some(program) = args.next() else {
        eprintln!("Can't restart: no argv[0]");
        return;
    };
    let err = std::process::Command::new(program).args(args).exec();
    eprintln!("Failed to restart: {err}");
}

/// Runs the settings keybind (a shell one) or `keymap.set` binding for this key press, if any; whether there was one
fn run_binding(event: &UIEvent) -> bool {
    let &UIEvent::Key {
        symbol,
        modifiers,
        raw_keycode,
        pressed: true,
    } = event
    else {
        return false;
    };
    // an applet recording a keybind gets every key
    if sonamu_common::capturing() {
        return false;
    }
    // the buffer line's keys shadow them, like a minibuffer's keymap
    if sonamu_common::BUFFER_MODE.load(std::sync::atomic::Ordering::Relaxed)
        && symbol.is_some()
        && !modifiers.logo
    {
        return false;
    }
    let mods = [
        modifiers.ctrl,
        modifiers.alt,
        modifiers.shift,
        modifiers.logo,
    ];
    let settings = sonamu_common::settings::get();
    // Sonamu commands go to the applets (`is_keybind`), after Luau's bindings
    if let Some(Action::Shell { shell }) = settings
        .all_keybinds()
        .find(|keybind| keybind.matches(symbol, raw_keycode, mods))
        .map(|keybind| &keybind.action)
    {
        Keybind::run_shell(shell);
        return true;
    }
    // from Luau (`keymap.set`)
    let symbol = match symbol {
        Some(KeySymbol::Char(c)) => Some(c),
        _ => None,
    };
    if let Some(id) = sonamu_script::binding(symbol, raw_keycode, mods) {
        sonamu_script::run_binding(id);
        return true;
    }
    false
}
