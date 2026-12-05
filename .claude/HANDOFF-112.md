# Handoff: #112 project management

Design log: issue #112 (comment "Design decisions"). Component docs: `sonamu_sttk/src/nodular_applet/CLAUDE.md` (Groups, Links), `.claude/SESSIONS.md` (store, world).

## Built (on `dev`)

- Groups: old project node, Super+G, `wrap_group`; old `"project"` saves load as groups.
- Store (`project_store.rs`): `$XDG_DATA_HOME/sonamu/projects/<16-hex id>/{project.json,workspace.json}`, `tree.json` hierarchy, root `0000000000000000`, `.trash/`.
- World = root project's work space; `session.json` keeps screens/focus.
- Links (`project_link.rs`, `project_host.rs`): one host per loaded project owns its `GroupApplet`; every link is a `LinkView` whose screens are a range of the project's, so each has its own focus and size. Underlined in the treeview, project's icon. Self-containing links become `broken_link` (`inside`).
- Project manager (`project_manager.rs`): Super+P, overview `+ project (p)`; icons/colors; create, rename, trash.
- Project overview: collapsible hierarchy (`h`).
- Node uids random (< 2^53).

## Awaiting the user's verification

1. Old `"project"` saves load as groups (alias).
2. Old session `tree` used once if the root project has no `workspace.json`.
3. Projects save every 2 s and on quit; unload 1 s after their last link.
4. Deletes go to `.trash/`, never erased.
5. Keys and project requests go to the link used last (click, key, focus, swipe).
6. Manager keys: Ctrl+N sub-project, Ctrl+R rename, Delete ×2 trash (Shift: with sub-projects), Esc clears filter then closes, click selected row opens.
7. Open projects can't be renamed/deleted from the manager.
8. Hierarchy view starts expanded; itself marked "(this)".
9. Open: Enter on an open project jumps to its link (Q18), so a second link needs Luau. Recommended: Enter places a new link, Shift+Enter jumps.

## Next steps

- Apply the answers above (9 is a small change in `ProjectManagerApplet::open`).
- Moving projects in the hierarchy (manager drag, or keys), via `tree.json`.
- Promote a group to a project (deferred by the user).
- Underline links in the zoom-out view.
- Per-link `is_traversing` and `awaiting_wl` (now the project's).
- Same wl tile in two links at different sizes on one screen: drawn at one size.
- Fallback logged in #112: world owned by the session instead of the root project.

## Testing

Headless per `.claude/TESTING.md` with `SONAMU_PROJECTS`/`SONAMU_SESSION` in a temp dir. Links can be placed with `sonamu-msg eval 'context.focus():add_child("link", {"<id>"})'`; `node:inner()` reaches a link's work space.
