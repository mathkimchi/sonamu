# Browser (#163)

Sonamu is the tab manager: each page of its own Chromium is a `browser` node (siblings are the tabs). Unmodified system Chromium, no CEF. The Firefox extension (`extras/firefox`) stays for plain wl Firefox.

## Chromium (`chromium.rs`)

- One process (`BROWSER`), own profile `$XDG_DATA_HOME/sonamu/chromium`, `--ozone-platform=wayland`, setting `chromium.{path, args}` (path unset: `standard_keybinds::chromium`, first installed of `CHROMIUMS`). DevTools protocol over `--remote-debugging-pipe` (`--disable-blink-features=AutomationControlled`: else `navigator.webdriver` and Google refuses sign-in) (fds 3/4, NUL-ended JSON; `pipe_fds` in `pre_exec`); one reader thread. Exits when Sonamu does (pipe closes).
- Each page is an `--app` window (no tab strip/toolbar; `Target.createTarget` and `target=_blank` give tabbed windows). The first page launches Chromium; later ones run a helper `chromium --app=...` that hands it to the running instance.
- Window ↔ target: a page opens at marker url `data:,sonamu-<pid>-<n>`, so Chromium names its window `chrome-_,<marker>-Default` for good (`app_id`); the target is the one created at that url. Then attach (flat session), `Page.enable`, `Page.navigate`; once the url commits (`Target.targetInfoChanged`), `Page.resetNavigationHistory` drops the marker entry.
- Url from `targetInfoChanged`; title from the window's (`WlSurfaceEvent::Title`; the protocol doesn't report title changes); favicon from the window's icon (`WlSurfaceEvent::Icon`, xdg-toplevel-icon, #184), drawn in place of its Nerd Font icon (`treeview_app_icons` at its root); loading from `Page.frameStarted/StoppedLoading`. While loading, setting `spinner`'s frame is its icon (`treeview_icon`, favicon left out), stepped in `update` (`AppletContext::wake_after` for the next frame). Back/forward: `Page.getNavigationHistory` → `navigateToHistoryEntry` (`Waiting::Go`; `history.back()` didn't work after a link click).
- History (`Restore`; the protocol can't set it): saved urls are gone to in turn with `Fetch` answering each document with `FAKE_PAGE` (no network; `no-store`; shown again from the bfcache it reloads), then `Fetch.disable` and the current entry loaded (`Page.reload`, or `Go` back). Kept: http(s)/file/data/about urls, the current one always, no consecutive duplicates (same-url navigations add no entry: it'd wait forever). Steps on `targetInfoChanged` matching the next url; a single url isn't faked and any commit ends it (redirects). After each commit outside a restore, `Page.getNavigationHistory` → `PageEvent::History`.
- A page's new window (`openerId` one of ours: `target=_blank`, `window.open` without opener; none: Ctrl/middle-click tabs, which Chromium opens itself, taken as the page last clicked in (`Page::clicked`), else any; `devtools://` left alone) is closed once its url is known (not `about:blank`, which `window.open()` commits first; a blank one written by script stays a plain wl tile) and opened as a new page, its child (`PageEvent::OpenPage` → `Open`, focused). One that can reach its opener (`canAccessOpener`: sign-in popups that post back to it) is left as Chromium's plain wl tile. Dropping a `Page` closes its target.

## Applet (`mod.rs`)

- `BrowserApplet`: url bar row (back, forward, reload (accent while loading), url) over its window. Awaits the window by app id (`AwaitedWl { pid: 0 }`: no client has pid 0, so only the app id matches) and takes it (`take_wl_surface`), like the file manager's documents: mouse below the bar and resizes go to the surface, `WlKeyboardFocus` is the surface unless the url bar has the keys.
- Url bar: a click, or keybind command `url_bar` (unbound by default; `is_keybind` takes any `standard_keybind`); Enter goes (`to_url`: no scheme → https, `/path` → file, no `.`/`:` (but `localhost`) or a space → Google search), Esc back to the page. The url opens selected (`TextInput::selected`): the first char typed replaces it, Backspace clears it. A new page (Super+N `spawn_browser`, Super+Shift+N `_sibling`, a group's `+ browser`, treeview New › Browser: all `standard_keybinds::browser`) starts in its url bar.
- Commands: `url`, `navigate(url)`, `back`, `forward`, `reload`, `url_bar` (node `title` is the page's). Saved as `browser [url [current urls...]]` (`parse_args`: its back/forward list and the url's index in it; dropped if that isn't the url, eg typed and not committed), so closing then Super+R, or a session restore, rebuilds its history.

## Gaps

- A popup with an opener is a plain wl tile (no url bar). A new page's window flashes first (and loses POST data).
- Profile directory fixed at `Default` (`--profile-directory` in `args` breaks matching). No downloads/permission UI beyond Chromium's own; search engine fixed (Google).
- A restored history keeps no scroll positions or form contents (Chromium's own restore does); a POST entry becomes a GET.
- Typing in the url bar is untested live (keys can't be injected headless).
