# Tree list component, and the project overview's sub-projects

## Why

Every native list that shows a tree (world treeview, file manager, project manager, project overview) builds rows,
selection, scrolling, keys and clicks on its own, so they look and behave differently. One component in the UI kit
makes them alike. Its first new use: the project overview's hierarchy becomes a sub-project list you can select in,
add to and open from.

## Goals

- `sonamu_sttk::ui::tree_list`: draws a flattened tree and turns keys and clicks into actions. Click, arrows, Enter,
  numbers.
- Numbers work as traversal's: `1`–`8` the selected row's nth child, `9` its last child, `0` its parent.
- Used by the project overview (new), project manager, file manager and world treeview.
- Project overview: the sub-project list is collapsed and unfocused by default; it is focused iff expanded.

## Non-goals

- Drag and drop, right-click menus, close buttons, inline renaming: stay in the applets that have them, drawn on
  top of / beside the component.
- The world treeview gets no new keys: it keeps traversal's (its selection is the world focus).
- Future idea, not now: a vim-like mode in which all traversal keys (Tab, `w`/`s`/`a`/`d`, numbers) work in any
  tree list, and arrows/Enter could reach the world treeview.

## Anti-goals

- Lists that drift apart again (each re-adding its own selection/scroll/hover code).
- The component owning or reading applets' data (worlds, folders, the project store).

## Approaches

1. **Chosen: a list widget, data stays with the applet.** Each frame the applet hands it flattened rows; it keeps
   selection (by id, survives rebuilds), scroll, hover; it draws and returns actions. Fits the treeview (selection
   set from focus each frame) and the file manager (folders read lazily by the applet).
2. Loose helpers (row drawing, key navigation functions), each applet keeping its own state: least churn, but most
   duplication stays.
3. The widget owns the tree via a trait (children, labels) and tracks collapse: tidiest API, but the world tree's
   collapse lives in the node tree and the file manager reads folders lazily, so both fight it.

The user left the choice to Claude ("do what is best"); 1 is Claude's call.

## Design

### Component (`sonamu_sttk/src/ui/tree_list.rs`, documented in `ui/CLAUDE.md`)

- `TreeRow<Id>`: `id`, `depth`, `text` (icon + label, as spans or a string), `color: Option<Color>`,
  `expander: Option<bool>` (`Some(collapsed)` if it has children), `dim` (inactive/dragged: half alpha),
  `underline` (project links), `mark` (trailing text, eg the manager's `●`).
- `TreeList<Id>` state: `selected: Option<Id>`, `scroll`, `ScrollSteps`, `hovered: Option<usize>`.
- `handle_key(&mut self, rows, key, modifiers) -> TreeAction<Id>`:
  Up/Down (`ui::step`), PageUp/PageDown (`ui::page`), Left (collapse if expanded, else parent), Right (expand if
  collapsed, else first child), Enter (`Open`), `1`–`8`/`9`/`0` (child n / last child / parent; with nothing
  selected, `1`–`9` pick among the top level). Returns `Moved`, `Open(id)`, `Toggle(id)` or `Ignored`.
  An option turns numbers off (the project manager types them into its filter).
- `handle_mouse(&mut self, rows, event, area) -> TreeAction<Id>`: hover; wheel scroll; left press on the expander
  toggles; a press selects; a press on the selected row opens (like the project manager today).
- `draw(&self, rows, area, focused) -> Vec<UITree>`: rows at `PAD + depth * INDENT`, indent guides, expander
  `▾`/`▸`, selection (`selected_bg` focused, `raised_bg` not), hover (`raised_bg`), underline, dimming, scrollbar.
  Follows the selection when it moves (`scroll_to`), scroll clamped (`max_scroll`).
- `fn target(depths: &[usize], from: Option<usize>, move) -> Option<usize>`: the depth-only navigation now in
  `traversal::target` (child n, last child, parent, sibling, next/prev). `traversal::target` keeps its path,
  remembered-child and widen-the-view-root parts and calls this.

### Project overview (`group_applet.rs`)

- Header row `▸ sub-projects  (h)`; collapsed and unfocused by default. `h` or a click on it expands it and gives it
  the keyboard; `h` again, Esc, or a click on the header collapses it and gives the keyboard back (focused iff
  expanded). While focused, its keys come before the overview's (`r`, `d`, ... still work for keys it ignores;
  arrows no longer reach the zoom-out view).
- Rows: a `+ new sub-project` row, then the project's whole subtree (direct sub-projects at depth 0), icons in
  their colors; no parent or `(this)` row. Read from the store every `HIERARCHY_AGE` while expanded, as now.
- Open (Enter, click on the selected row): places a link to that project inside this project's work space, under
  its root (`project_link::link`, `add_child`), and focuses it.
- `+ new sub-project`: makes "Project" under this one (`ProjectStore::create`, latest tree) and opens it as above.
- The list scrolls; Claude's call: it takes at most half the overview's height, the zoom-out view the rest.
- The hint row names the list's keys while it is focused.

### Adopting it

In order, each its own commit, behavior kept unless listed:

1. Component + overview sub-projects (new).
2. Project manager: its rows, selection, scrolling, keys (numbers off, typed into the filter); its filter, header,
   inline rename, Ctrl+N/Ctrl+R/Delete stay.
3. File manager: its list. Behavior change (Claude's call, for consistency): a click selects, a click on the
   selected row opens it (folders toggle), a click on a folder's `▸` toggles it. Today one click opens or toggles.
   Keys: Up/Down, Left/Right, Enter as now; `j`/`k`/`h`/`l` kept by mapping them before the component.
4. World treeview: drawing, hover and scrolling from the component; selection set from focus each frame; clicks
   still focus (its own actions). Kept on top: drop marker, close button, focus marker, menu, drag. Its collapse and
   inactive state, now read from label prefixes, become `expander`/`dim`. Keys: traversal, unchanged.

### Settled after review

- Keys: the overview isn't traversing (`GroupApplet::is_traversing` is false at its root), so plain keys (arrows,
  digits, Enter) already reach `handle_overview_key`: the list is applet-local, no runner/keybind changes.
- Open: the group owns its tree, so it adds the link like `add_new` does (`holder.tree.add_child(root, link)`, then
  `focus`). A project already open gets another link (as the manager's Enter since 63a546e).
- Claude's calls: clicks on the list's rows keep it focused; only `h`, Esc and the header collapse it. Opening on a
  press of the already-selected row (as the manager today; no drag in the lists that open). The project manager's
  digits go to its filter (numbers off). The treeview never calls `handle_key`: it sets `selected` from focus
  (`set_selected`) each frame and maps click actions to its own focus/collapse/view-root actions. The sub-project
  list gets at most half the overview's height.

## Left to the builder

- Exact names and signatures; whether text is spans or a string.
- Whether the treeview's per-screen pointers each own a `TreeList` or share one.
- Tests: `tree_list::target` (move traversal's depth tests), key and click actions, selection surviving rebuilds.
