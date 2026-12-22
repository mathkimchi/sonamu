# Status bar (#150)

Replaces DMS (bar, notifications, tray, OSD). Code: `sonamu_sttk/src/nodular_applet/status_bar/`.

## Architecture

- Own client (`StatusBarApplet`, `ClientHandle<BarRequest>`) held by the runner beside the root, like a layer surface. Publishes `BarInput` (height, input areas, `popup`, `keys`); the runner gives the root screens minus its row and routes to it: mouse in its areas, presses while `popup`, keys while `keys`, bare Esc while `popup`.
- Root ↔ bar via the runner: `BarState` (`pinned`), `PinSideView` (arrow: left click pins the tree or unpins; right click opens `side_view_menu`), `ActivateScreen`, `Open` (hub's Settings row), `Restart` (hub's Power › Restart Sonamu: the runner sends the root `CloseRequest`, then re-execs `argv[0]` once `run`'s loop ends), `BarCommand` (`sonamu.bar_layout`, effect-checked by the root). The runner's `launcher` keybind (Super+D) sends the bar the `launcher` command itself (`StatusBar::toggle_launcher`), also while the launcher has the keys. Brightness is the runner's (#158): `StandardEvent::Brightness` (slider = main screen's; OSD names the screen), slider → `BarRequest::SetBrightness`.
- Segments: tree arrow, launcher, time | tray, bell, resources, hub. `layout` drops segments on narrow screens (`LEFT_OUT`); wide popups drawn `Scaled` (`fit`).
- Text is monospace by column (`Lines`, `char_width()` = 0.6 em; Nerd Font icons = 2 columns). `widgets.rs`: `Button` (draws and hit-tests together), `ScrollList`.
- Services on threads, pinging the bar: `system.rs` (no ping: readings are drawn with the clock's next second, not in frames of their own; sysfs battery, power-profiles D-Bus, `/proc`, logind for the hub's Power rows (restarts and shutting down ask for a second click, `StatusBar::confirming`); processes only while open; sets power-saver once on tty; the popup's lid toggle holds a logind `handle-lid-switch` inhibitor, red moon beside the battery while held, off on start), `notifications.rs` (zbus 6 server), `tray.rs` (StatusNotifierWatcher + host, polls items every 2 s, DBusMenu), `controls.rs` (`pactl subscribe`, `nmcli`, `bluetoothctl`, `wpctl`; `command_within` timeouts; actions on one worker thread, in order, lists read once after a burst, connects apart: `run_apart`), `desktop.rs`/`launcher.rs`, `crate::icons` (icon theme, resvg; also wl clients' by app id).
- Bus names are requested queued (`serve_queued`): with DMS running, Sonamu gets them once it leaves.

## Gotchas

- Don't `match` on `snapshot.lock()` when an arm locks again (deadlock).
- Popups and menus are opaque (`ui::popup_bg`): translucent ones showed text through (linear blending).
- What comes from outside (D-Bus, CLIs, `/proc`, `/sys`) is untrusted: sizes checked (`tray::pixmap`), text drawn through `cut` (one line), clicks carry ids or the thing itself (notification id, SSID, `Device`), not list indices. `Notify` replacing an id that isn't listed makes a new one.
- Mouse positions are the active screen's; a press on another screen may be above it (`on_bar`). Popup hit-tests go through `within`.
- Tests can't make a `StatusBar` (it starts the services on the real buses): test the parts.
- Headless audio: pass `PIPEWIRE_RUNTIME_DIR=/run/user/1000 PULSE_RUNTIME_PATH=/run/user/1000/pulse`.
- Tests touch real volume/wifi/power profile: run in `dbus-run-session`.

## To do

- Calendar is a placeholder; wifi can't prompt for a password.
- `pactl subscribe` isn't killed on exit. Tray: no tooltips, no unregistered signal, `IconThemePath` ignored. Notifications: no inline images, store never trimmed.
- Example `settings` still reads DMS colors.
