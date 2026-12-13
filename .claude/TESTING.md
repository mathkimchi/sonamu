# Headless testing

- Host: `WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 sway -c <conf>` (GPU renderer). Short `XDG_RUNTIME_DIR` (eg `/run/user/1000/sonamu-test`); socket `wayland-1`; size via `swaymsg output HEADLESS-1 resolution WxH`. No sway: `nix-shell -p sway --run 'which sway'`. Xvfb doesn't work.
- Sonamu: `dbus-run-session -- env SONAMU_SESSION=<test json> SONAMU_CONFIG=<empty dir> SONAMU_PROJECTS=<temp dir> XDG_STATE_HOME=<temp dir> SONAMU_SCREENS=2 SONAMU_BACKEND=winit target/debug/sonamu_sde`. Never use the real session, config or project store (unset `SONAMU_PROJECTS` is the real one: a test instance loads the real root world and saves its windows into it); kill test processes by PID only. Rebuild `--bin sonamu_sde`.
- Screenshots: `grim` on the sway socket. `cmp` two PNGs to check a refactor.
- Pointer: `wlrctl` drops its pointer between calls. Use a tiny client (`wayland-client` 0.31 + `wayland-protocols-wlr` 0.3, `--offline`) binding `zwlr_virtual_pointer_v1`, reading `move x y`/`click [btn]`/`scroll dy`/`sleep ms` from stdin. Move twice before clicking; coords include sway's title bar.
- Keys: `wtype` is unreliable (keys arrive as Escape or not at all). Prefer `sonamu-msg eval` and unit tests; check what the root got.
- Gestures can't be injected: use a temporary env-gated timer calling `handle_swipe` / `traverse`.
- Session JSON can stand in for input (inner children, `Wl` placeholders, deep `focus`).
- Clipboard: `wayland-info | grep data_control`, `wl-copy`/`wl-paste` against Sonamu's socket.
- Sonamu strips the dev shell's `LD_LIBRARY_PATH` from clients (`connect_wl_client`, #153), so test apps the way Sonamu launches them: via `startup`.
- Chromium (`browser` applet): `/opt/pw-browsers/chromium-*/chrome-linux64/chrome` if there; test settings `"chromium": {"path": ..., "args": ["--no-sandbox", "--disable-gpu"]}` (root needs `--no-sandbox`; `--disable-popup-blocking` lets a page's script `window.open`); set `XDG_DATA_HOME` to a temp dir (its profile). Clicks via the virtual pointer client work (links, url bar buttons).
- Tray: a small zbus program serving `StatusNotifierItem` + `dbusmenu` in the same `dbus-run-session`.
- Frame timings: `SONAMU_PROFILE=1` (see `sonamu_common/sonamu_ui/CLAUDE.md`), release build.
- Real session log: `journalctl --user -u sonamu` (its build: `~/.local/state/sonamu-build.log`). Fuzz (seeded xorshift `Rng`, replayable): `root_node_applet::tests::swipes_keep_every_tab`, `node_tree::tests::random_edits_keep_the_tree`, `tree_list::tests::random_use_stays_consistent`, `layout::tests::random_layouts_never_overlap`, `settings_file::tests::format_reads_back`, `touchpad_tap::tests::random_input_keeps_buttons_paired`; raise their counts locally to hunt.
- In-process tests (`root_node_applet::tests`, started by `start`) run the real tree on a calloop loop; their project store is a temp dir (`projects_path` under `cfg(test)`). The key capture is the process's: a test starting one holds `CAPTURE` alone. Links: `closing_one_link_keeps_the_other`.
