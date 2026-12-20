# Runner (sar)

Runner-only unless noted; the tree doesn't know about these.

## Wayland

- Scale: only wl clients are scaled; Sonamu's UI is physical px. Logical space = physical / scale. Display info comes from the UI thread as `DisplayNotification::Info`.
- Keyboard focus follows Sonamu focus: the root sends `StandardRequest::WlKeyboardFocus(Option<WlSurfaceId>)` after a batch that changed it (`NodeHolder::update_wl_focus`); the runner keeps the last (`wl_target`) to give the keyboard back itself (eg after a layer surface). Clipboard, IME, pointer locks follow. Only the focused toplevel is `Activated`.
- Toplevels register on map (first buffer, `register_toplevel`), so app id and fixed size are known. Registered = has a `wl_event_queues` entry. Only registered ones are `Suspended` without a tile (`set_tile_areas`): Chromium never draws its first frame while suspended. One that unmaps (null buffer) gets an initial configure again on its next commit (`configure_remapped`).
- Clients are untrusted: a buffer larger than the GPU's textures isn't drawn (`destination`); layer surfaces' sizes, margins and zones are bounded (`layer_shell::bounded`), and a zone only shrinks its screen's usable area.
- Window geometry is the tile (#55, like niri): drawn at `-window_geometry.loc`, `Tiled*` states, clipped to geometry; the root's subsurfaces that'd be clipped are slid in (`slide_into`; eg Chromium's bubbles, `wl_subsurface`s placed off an app window's left edge).
- Event times are CLOCK_MONOTONIC ms (`now_input_time`; libinput's own for its events): Firefox's pan gestures rely on it. Touchpad scroll stop → `wl_pointer.axis_stop`.
- IME text and relative motion are `DisplayNotification`s, not `UIEvent`s (`UIEvent` must stay `Copy`).
- One wl output per screen (`smithay/outputs.rs`, `SmithayState::outputs` by `screens`), named after its monitor's connector (like heads; DRM sends `Monitors` before `Screens` for this), else `window-<i>` (in a window; on a tty none before the first `Screens`). Layer surfaces go on the output they ask for, else the pointer's screen's (none yet: main); each screen's usable area shrinks by its own exclusive zones (`arrange_layers`, window logical coords); a gone output closes its layer surfaces; its global is disabled, destroyed 10 s later (else its name is reused at once, and xwayland-satellite drops the new output). Tiles enter their screen's output (`set_tile_areas`), floating ones the pointer's. Capture (`DisplayRequest::Capture(screens)`) crops the frame showing the output's screen: the window, or on DRM each monitor showing a requested screen (`DrmOutput::shows_any`). Presentation's sync output: the main one.
- wlr-output-management (#158, `smithay/output_management.rs`, eg wdisplays, kanshi): heads from `DisplayNotification::Monitors` (DRM only), one mode each. Clients turn monitors on/off and move them for this run (`OutputManagementState::overrides`, sent before setting `displays`; a `displays` change drops them, like niri); mode/scale/transform/adaptive sync changes fail (#164, #165); overlapping or all-off configurations fail.
- Brightness (#158, `brightness.rs`): per monitor; laptop panel (eDP/LVDS/DSI) → backlight (`brightnessctl`), `displays.<name>.ddc` → `ddcutil --bus <ddc i2c>` (both run on one thread, latest level only), else software (`DisplayRequest::SoftwareBrightness`: black over the output, cursor included, also in captures). Keybind command `brightness(step)` (screen under the pointer), the hub slider (`BarRequest::SetBrightness`: main screen). Each change → `StandardEvent::Brightness` to the bar (OSD, slider) and the root (session `brightness`); the root sends `SavedBrightness` at start; those and levels set since are set as monitors connect (not backlights).
- Fullscreen (#121, `SmithayState::fullscreen`): covers its screen (overlay layers above), gets the mouse, until it stops or focus leaves its tile (`focus_wl_keyboard`).
- Floating (#148, `smithay/floating.rs`): toplevels with a parent or min == max size. Centered on the pointer's screen, over layers, focused like a layer surface (`layer_focus`). Super+left drag moves (`floating_drag_mouse`, `super_held`).
- Toplevel icons (#184, `smithay/toplevel_icon.rs`, xdg-toplevel-icon): applied on the next commit (`pending_icons`), sent as `WlSurfaceEvent::Icon` (largest shm image, else the name; at registration if set before). Nothing uses it now: the browser fetches favicons itself (#189); plain tiles keep their app's icon.
- Drag icon (wl DnD): drawn once over everything at the pointer (`dnd_icon_element`), not per tile (#169).
- Pinch (#152, DRM): to the wl pointer focus (`AppletRunner::pinch`, `zwp_pointer_gestures_v1`); with none, to the root as `UIEvent::Pinch` (`NodeTree::zoom_pinch`). Swipes/holds aren't forwarded.
- Magnifier: Ctrl+Super+scroll sets `magnification`; `redraw_ui` wraps the scene in `UIElement::Scaled` around the pointer (input not remapped). DRM cursor scales (`cursor_scale`). Glyphs above `MAX_GLYPH_EM` are scaled up, not rasterized bigger.
- No Xwayland of its own (xwayland-satellite via `startup` + `env.DISPLAY`). Launched programs get setting `env` (defaults prefer Wayland; exported to D-Bus on tty) and `WAYLAND_DISPLAY` from `SONAMU_WAYLAND_DISPLAY` (`connect_wl_client`; not in Sonamu's own env, `AppletRunner::run`).
- Display manager session (#180, `assets/session`, like niri's): `sonamu.desktop` → `sonamu-session` (login shell, refuses if `graphical-session.target` is active, imports env) → `sonamu.service` (`Type=notify`, binds `graphical-session.target`; logs: `journalctl --user -u sonamu`). On tty, `READY=1` after `export_session_env`. On exit, `sonamu-shutdown.target` stops the session's services. Installed by the flake (`providedSessions`).
- Gotcha: a client whose buffer fills (eg resize flood) is dropped with only `ConnectionClosed` in the log.

## Wallpaper (#104, `wallpaper.rs`)

- Setting `wallpaper` (`battery_wallpaper` while `battery::on_battery`; `sync_wallpaper` on settings changes and when it flips), drawn first in `redraw_ui` (under background layers). The runner subscribes to settings; a timer at a shader's `fps` asks for its next frame (`next_frame`; other redraws reuse the last) and redraws (not under fullscreen), and checks its file for changes (1 s otherwise).
- Shaders: Shadertoy-style GLSL (wgpu `glsl` feature) between `PREAMBLE` (uniforms as `iTime`, `iResolution`, `iFrame`, `iMouse` = 0) and `EPILOGUE` (`main` flips to Shadertoy's bottom-left origin). `.wgsl` files (`Language`): `WGSL_PREAMBLE` (the same buffer as uniform `wallpaper`, `frame` a `u32`: GLSL bitcasts) and `WGSL_EPILOGUE` (calls `main_image`); a file declaring `wallpaper` itself (for editors) gets no preamble, but must match it (`declared_layout`). Checked with naga first (errors are a notification, at the user's lines; the last wallpaper stays). Rendered into an `Rgba8Unorm` texture at `scale`, sampled through an sRGB view (Shadertoy colors are display values). A due frame's pass is the texture's `GpuWork` (drawn by the renderer; `redraw_ui` calls `content` twice, so the element is kept until the next frame).
- A file is loaded once per change (`Watched`), so a broken one isn't retried every frame. An image larger than the GPU's textures is scaled down to fit when loaded (`fit`; the renderer skips such images).

## Socket (`$SONAMU_SOCKET`, `sonamu_common::msg`, `msg_socket.rs`)

- `$XDG_RUNTIME_DIR/sonamu-<wl socket>.sock`. `sonamu-msg open <applet> [args]` → `StandardEvent::Open` to the root, placed like a new wl surface: into the focused applet (`take_open`) or as the focused node's child (`NodeHolder::open`). Relative path args are made absolute. Exit 1 if unreachable (xdg-open falls back).
- `sonamu-msg open-file <path>` → the root's `open_file` command (`opener`, `.claude/SETTINGS.md` `open_with`), answered like `eval`. `assets/sonamu-open.desktop` (opt-in xdg default).
- `eval`, `subscribe`: `.claude/COMMANDS.md`. `assets/sonamu-file-manager.desktop`: default folder handler.

## Clipboard

Native applets use `sonamu_common::clipboard` (not `arboard`: wrong compositor). `paste`: runner pipe, the selection owner writes (`SmithayState::write_clipboard`, 1 s timeout). `copy`: runner owns the selection (`set_clipboard`). `Target::Primary` likewise. Luau `clipboard.copy/paste`. Prompts copy last output with Ctrl+Shift+C.

## Notifications

`sonamu_common::notification::Replacing` via `busctl`, served by the status bar. Used by settings reloads and battery (`sonamu_sar::battery`: 20%, critical 10%, polled 5 s, also `on_battery`). `notification::send`: one that doesn't replace (finished downloads). Keep tests from sending them.
