# Sonamu

Rust Wayland compositor: native applets and wl clients in one recursive tree.

# Crates

- `sonamu_common`: shared by compositor and applets; `sonamu_ui` (UI protocol), `sonamu_sync` (sync primitives), `sonamu_command` (node commands)
- `sonamu_sar`: server-side framework (runner); `sonamu_sde`: main binary
- `sonamu_script`: Luau thread (`eval`)
- `sonamu_sttk`: client tools and core clients; `sonamu_standard_tabs`: native applets
- Floats to px: `display_units::ToPx` (`.to_px()`); gap/border: `Settings::gap_and_border_px`
- `cargo machete` for unused deps
- DEVLOG.md is 10k+ lines: read with tail

# Architecture

- Runner holds only the root's `ClientHandle`. The tree (`NodeTree`, slotmap, `nodular_applet/node_tree.rs`) lives in the root's thread (`RootNodeApplet`).
- Each node's main is an applet on its own thread behind a `ClientHandle`. Applets reach their node only via `NodeRequest`s (`AppletContext`), tagged with its `NodeId`; an applet owns its inner tree and changes children only by those requests.
- wl tiles are `WlSurfaceApplet`s (`NodeTree::wl_surfaces`). Focused tile's keys go runner → client unless `root_node_applet::is_keybind`; other traffic: `WlSurfaceRequest` on `wl_request_queue`, `WlSurfaceEvent` on `wl_event_queue`.
- Holder-read client state (surface, treeview): `SharedState`/`StatePublisher`, `Damage(kind)` → `DamageAck(kind)`, at most one unread publish; `ClientHandle` acks only the first read of a publish (`SharedState::take_unread`: an ack wakes the client); surfaces equal to the last aren't published (`flush_changed`), so they cost no redraw.

# Docs

Component docs are `CLAUDE.md` beside their code; keep each component's instructions there, cross-cutting ones in `.claude/`.

- Runner (Wayland, socket, clipboard, notifications): `sonamu_sar/CLAUDE.md`; rendering: `sonamu_common/sonamu_ui/CLAUDE.md`
- World tree, ownership, pluck/place, groups, focus, traversal, zoom-out, treeview, screens: `sonamu_sttk/src/nodular_applet/CLAUDE.md`
- Status bar: `sonamu_sttk/src/nodular_applet/status_bar/CLAUDE.md`
- Native applet UI kit, UI consistency: `sonamu_sttk/src/ui/CLAUDE.md`
- Settings editor: `sonamu_standard_tabs/src/settings_editor/CLAUDE.md`
- Browser (Chromium pages as nodes, DevTools protocol): `sonamu_standard_tabs/src/browser/CLAUDE.md`
- `.claude/`: glossary `CONTEXT.md`, sessions `SESSIONS.md`, settings `SETTINGS.md`, commands and Luau `COMMANDS.md`, headless testing `TESTING.md`

# Rules

- Change only what's asked; keep it small, simple, idiomatic Rust, self-documenting.
- A vague reply does not mean anything; clarify.
- Challenge prompts that might contain a mistake, misconception, or oversight.
- Report issues we missed.
- Terse everywhere, including Claude docs; keep them current.
- Never edit `docs/`, `README.md` or `DEVLOG.md`.
- Commit frequently. Pre-commit hook (`.githooks/`, `core.hooksPath`) runs `cargo fmt` and clippy `-D warnings`.
- A Claude `PostToolUse` hook (`.claude/settings.json`) rustfmts each edited `.rs` file.
- Fix mistakes systematically.
  When fixing a bug, make the buggy state unrepresentable if possible
  or commit a failing test before fixing.
  Fix behavioral mistakes by updating memory or suggesting an update to the Claude rules,
  but don't write these rules without confirmation.
- Unless in autonomous mode, run non-trivial decisions by the user before implementing, e.g. anything user-visible or contradicting what's written (code, docs, earlier decisions). State assumptions as questions.

# Delegation

To save tokens, the main agent may delegate; it decides, using its best judgement:

- `cargo-check` (Haiku): cargo builds, clippy, tests; returns only failures.
- `Explore`: searches across crates.
- `rust-edit` (Sonnet): mechanical multi-file edits you fully specify (change, files, acceptance check). Review its `git diff`, then commit yourself.
- Design, architecture, debugging and small edits: do them yourself.
