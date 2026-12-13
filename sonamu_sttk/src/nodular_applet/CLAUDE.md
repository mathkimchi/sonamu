# World tree

## Structure

- `WorldTree<T>` (`sonamu_common/src/utils/tree/world_tree.rs`): `Base(T)` or `World(RecursiveTreeNode<WorldTree<T>>)`. A node's value is a raw value or a whole **inner world**: down is either its children (same world) or its inner world (one layer deeper). The treeview shows inner children, then own children, alike.
- `WorldTreePath` = `Vec<Step>`: `Child(i)` (same world), `Inner(i)` (child of the current node's inner root). An inner root is its node's row: no path of its own, every row has exactly one path. `split_world` / `join` / `push_inner` convert.
- Paths between client and holder are relative to the client's own treeview. Up: holder prefixes (`NodeHolder::full_path`). Down: `split_world`, rest to the main as `Pluck`/`Place`/`Focus`. `None` = "at your focus".

## Ownership

- **Node** (`nodular_applet/node_tree.rs`): optional main (applet behind `ClientHandle`) + children. Its world-tree value is the main's published treeview.
- **`NodeTree`**: slotmap of nodes, one world, held by a **`NodeHolder`** (`node_holder.rs`): the root's (`RootNodeApplet`) and each group's. Shared logic: pluck/place, node requests, wl surfaces, wrapping, directory. Requests it can't do itself are returned for its own node.
- `NodeTree` invariants: on the type, checked by `check_invariants` (fuzz `node_tree::tests::random_edits_keep_the_tree`; `NodeHolder::finish` in tests). Other `NodeId`s it keeps (panes, screens, swipe, zoom state) may outlive their node and are checked where read. A request's `NodeId` may be of a node that is gone (sent before its applet ended): what holders call with it takes that (`focus`, `spawn_target`, `close`, ...; `place` and `unwrap` fall back to the root). The holder doesn't pass its `FocusSelf` up, and what it gives back (`Open`, `AddWlSurface`) goes where a new one would, at the focus; so does what is passed to a main that has ended (`try_send_event`). One child-removal (`splice_child`) and one main-replacement (`set_main`).
- Applets own their inner world directly (eg file manager documents), embedding applets (`AppletContext::embed`) on their own loop.
- Pluck/place moves ownership: `ClientHandle::detach` → `DetachedTree { main, wl_surface, inner_wl_focus, children, uid, awaiting, hibernated }` (what the node knew of its main goes with it) → `DetachedClient::attach` (queued requests replay). The structural node plucks itself if its applet has nothing pluckable; place adds as last child if the applet can't. Structural plucks run after the event batch (`to_pluck`): calloop panics detaching the dispatcher currently dispatching. A fast drag can drop before its pluck ends: `RootNodeApplet::last_drop` re-resolves the drop by node.
- Generic `StandardApplet` hooks: `pluck`/`place` (`Answer::Later` to answer afterwards), `close_requested(with_children)` (default close; wl asks client; group dissolves, or with children stops its contents and closes), `take_wl_surface` (default gives it back → node's child), `update` (after each batch), `is_traversing`, `node_action`.

## Closing

- Close: the node closes itself; its children go to its parent. A node holding inner children chooses: keep them (hand them to its parent, eg a group dissolves) or close with them.
- Close with children: a standalone node closes itself and its owner closes its children too, children first. A node holding inner children just closes itself; they go with it.
- The world's root (the root's group) never closes or dissolves, nor do its contents with it (`project_link::is_world_root`, set by the root each batch); a world saved without it (dissolved before) is put back in one on load (`regroup_root`).
- Link: either close only severs it (like detaching): its project's contents aren't closed, other links to the project are unaffected. The project unloads after its last link goes (reference count). A close reaching the work space's root (eg Ctrl+W on the overview) closes the link used last instead of dissolving it (`GroupApplet::update`).

## Groups (`nodular_applet/group_applet.rs`)

- A plain `StandardApplet` holding a `NodeHolder`; nothing above knows it's a group. Its tree's root is a container (no main, the group's name) and *is* the group's row.
- Make: `NodeRequest::Wrap(GroupApplet::wrapper())` (Super+G, menu, hub). Dissolve: close it → `NodeRequest::Unwrap(contents)` replaces its node. Close with children closes its contents too (`deactivate_all`; restored with it from its saved `inner`).
- `holds_children`: new things for its node (keybinds, New child, drops, opened applets, wl windows) go inside, at its root. Flag lives on the initializer (`NodularAppletInitializer::holding_children`) to avoid a publish race. `NodeTree::child_target` puts a normal child right after it.
- Wl surfaces registered while focus is inside go inside; it reports `WlKeyboardFocus` up when it changes (`NodeHolder::update_wl_focus`; its node keeps it, `Node::inner_wl_focus`); a project also when its active screen changes (`retell_wl_focus`: its node is then another link's).
- Overview (focus at its inner root, `focused_node() == root()`): name (`r`, old name selected), directory (`d`, #93, completion), icon (`i`), color (`c`, #76: a square of it; `c` or a click shows plain + hue slider until a click pick, Enter, another click or Esc (gives the old color back); Left/Right step the hue, Space toggles plain; `Treeview::colors`, `NodeTree::title_color`), new rows (`p` project selector, new projects under this one if it is a link; `g` empty group, `t` terminal, `b` browser (`standard_keybinds::browser`)), zoom-out view below. Saved as `SavedTree::{label, icon, color}` on the inner root.
- `frames_itself` (published): a group showing panes isn't framed by its holder; its tree frames its panes. Not when its tree leaves a lone pane unframed (`always_frame` off, `NodeTree::frames_panes`, #159): then the holder frames it.
- Gaps: dissolving inside the file manager drops contents; panes in an unfocused group still draw focused borders; dissolving with a pending pluck/place inside loses the answer, as does an applet ending while asked (`NodeHolder::pending`); each nesting level adds an ack round trip.

## Links (#112, `nodular_applet/project_link.rs`, `project_host.rs`)

- A loaded project's work space (a `GroupApplet` with its id) runs behind a host thread (`project_host::Host`, `HOSTS`), in no tree: its one owner. Every link is a view (`LinkView`), saved as `link [id]`; the project unloads (saved, `Deactivate`d) `UNLOAD_DELAY` after its last link goes.
- Views are like monitors (#60): each link's screens are a range of the project's (`ScreenViews` in link order, active = the link used last, `activates`), so each has its own focus and size. A view republishes its share of the project's `screen_windows`/`screen_focus`/...; mouse and `FocusChain` screens are shifted (`on_project_screens`). The project's requests go to the link used last (its node uid is the project's, `tell_uid`), its answer to a pluck or place to the view that asked (`Host::asked`), damage to all; the first view to read acks (`ToHost::Read`). A view's event for a screen it doesn't have is dropped.
- Saving: the host every `SAVE_INTERVAL`, on unload, and the root's `save_session` (`save_all`) `flush` the project's saved tree to the store (`project.json` from its root's label/directory/icon/color, the rest `workspace.json`; unchanged ones skipped, `WRITTEN`).
- Cycles: worlds register their parent (`WorldParent`: a project for its work space and the root's world, else the group's node; `NodeTree::world_id`), links their project (`set_link`). Each update a view checks `inside` (up through worlds, and through every link of each project passed); if its project contains it, it `Replace`s itself with `broken_link` ("Link replaced to break cycle") before publishing. Restoring also marks links to the projects being loaded (`mark_ancestors`).
- Overview: below the new rows, `▸ sub-projects (h)`: collapsed by default; `h` or a click expands it and gives it the keys (focused iff expanded; `h`, Esc or a click collapses). A `ui::tree_list` (`SubProjects`, `sub_project_rows`): `+ new sub-project`, then the project's whole subtree (children at the top), icons in their colors, read from the store every `HIERARCHY_AGE` while shown, at most half the overview tall. Enter or a click on the selected row places a link to it inside this project's work space, focused (`open_sub_project`; `+ new sub-project` makes "Project" first); numbers like traversal's. Rows drag like the manager's (`project_link::move_project`), within the project; `+ new sub-project` dragged makes "Project" there.
- Treeview: a link's row is underlined (`Treeview::links` → `TreeviewRow::link`, like `colors`; its text span `Span::underlined`, not its lead; its zoom-out title too, `NodeTree::is_link`), in its project's color (`LinkView` adds it to `colors` at its root: a link saves no work space, so `group_color` has none) and keeps its project's icon (`project_link::icon` while unloaded, cached `META_AGE`).
- Project manager (`project_manager.rs`, Super+P = keybind `projects` → `add_child("projects")`): the store's tree with each project's icon and color, typing filters (matches and their parents). Arg: the project new ones go under (the overview's `p` passes its own; none: the root). Enter turns its tab into a link (`NodeRequest::Replace`), a new one even if the project is open; Ctrl+Enter focuses one of its open links (`project_link::open_link`, the `focus` command) and closes the tab, else is Enter; `+ New project` makes one under that project named after the filter and opens it. Ctrl+N new sub-project of the selected, Ctrl+R rename, Delete twice trashes (`ProjectStore::trash`, `.trash/`; Shift: with sub-projects, else they move up). Open projects can't be renamed (overview `r`) or deleted here. Dragging a row moves the project with its sub-projects (`project_link::move_project`, `ProjectTree::move_to`): onto a row's middle into it, its top/bottom edge before/after it; never into itself. Dragging `+ New project` makes one there (`project_link::create_at`, named after the filter) and starts renaming it.
- Gaps: Super+P's new projects go under the root (or the selected one); `is_traversing` and `awaiting_wl` are the project's, not per link.

## Focus

- Each node: `FocusIndex::Here` (focus ends at it: inside its main, else the node's selector) or `Child(i)`. Path built bottom-up; `Here` appends the main's published focus. No separate "selected" state (#145).
- Moving: the root picks the target row, sends `Focus(path)`; each holder focuses its node and passes the rest (`Focus([])` if it ends there). `NodeTree::focus_path` wakes hibernating nodes on the way.
- Traversing (`is_traversing`): focus at a node without a main, or in an applet's own selector (published `traversing`).

## Traversal (`nodular_applet/traversal.rs`)

Root-only, by **shown rows** (`view_tree_rows`: view root's subtree minus collapsed). Plain keys while traversing, else with Alt (`is_keybind`):
Tab/Shift+Tab next/prev; `w`/`s` sibling; `a`/`0` parent (widens past the view root); `d` remembered child (`RootNodeApplet::remembered`), else first; `1`–`8`, `9` nth/last; Alt+Enter = 4 down. Selector: Space collapses, Enter focuses zoom center.

Swipes (DRM only, `UIEvent::Swipe`, `handle_swipe`, `swipe.rs`):
- 4 up: leave innermost world (path up to last `Inner`, else `[]`). 4 down: `NodeTree::zoom_target` (recurses via `Treeview::zoom_focus`).
- 3 fingers: axis locks after 10 px; horizontal = siblings, vertical = ancestors/remembered children; natural direction. Settles on one of the two shown rows (`settle_target`), spring `Settle` (settings `swipe.*`, kept in range where read). Ctrl+Super+arrow = one step (`Settle::step`).
- Drawing: `StandardEvent::Swipe(SwipeView)` to the tree; `NodeTree::set_swipe` draws if both ends are its nodes, else passes in; different worlds: no animation. Same panes at both ends: focus ring stretches (`swipe::ring`).

## Strips (#144, `NodeTree::push_panes`)

Children side by side, full or half width (`Super+F`, `ToggleHalf`, saved `SavedTree::half`), `gap` apart, scrolled minimally to show focus (`Node::scroll`, active screen only). Only the innermost strip toward the displayed node is on screen. Key moves jump; swipes slide.

## Zoom-out view (#145, `NodeTree::zoom_window`)

- Drawn while focus ends at a node without a main. One row per depth down the center's chain (`zoom_rows`, `Strips::whole`), all in one `Scaled` (fits 4 × 3 views × pinch scale `ZOOM_PINCH`, ¼–4×). Center = `last_focus` if below focus, else remembered child.
- Arrows/scroll move the center, not focus; click centers then focuses; drag to a pane edge moves the node (`zoom_drop`, `move_node`); right press opens the treeview menu. Shift+C resets view.
- `zoom_out.view: free`: scrolls move the view (`zoom_free`, bounded, momentum `zoom_glide`); pinch/Ctrl+scroll scale around the pointer. Arrows slide the center back to the middle (`center_zoom_free`), keeping the scale.
- Animations: `ZoomAnim` (in/out spring), `zoom_pan` (its lateral part, to a sibling, slides only the center's row and below, #166), `move_zoom_panes`; `zoom_animating` drives holders' redraws (paced by `DamageAck`): the root damages its surface each batch and turns its loop again within `ANIMATION_TICK` (`RootNodeApplet::tick`), a group through `AppletContext::animate` (damaged in the batch, no extra turn of its loop; looks again every `ANIMATION_TICK`, as an unchanged frame brings no ack).
- Gotcha: a UI node with an explicit size clips its children, so the `Scaled` box covers `size` and panes sit in an equally big container.

## Treeview

- Drawn, hovered and scrolled by a `ui::tree_list` (`TreeviewPointer::list`, `list_rows`: `▾`/`▸` label prefixes → expanders, inactive/dragged → dim, links underlined); its selection is set from focus when focus moves, its keys unused (traversal's). The pointer keeps presses, drags, drops, double clicks, close buttons, the menu, and draws the focus marker, `×` and drop marker over the rows (`row_extras`).
- Each holder stitches nodes' published trees in as values (labels with Nerd Font icons from `saved`, `icon` in `node_tree.rs`; a wl client with only the generic one (#181, not in `WL_ICONS`) is drawn with its app's icon once loaded, in the treeview (`Treeview::app_icons`, like `links`) and zoom-out titles: `crate::icons::apps`, whose loads wake the root and groups (`icons::listen`)). Side-view slot: the root's column (`treeview.{side,width}`) holds at most one pinned view, `pinned: Option<SideView>` (`Tree`, `History` (`history_view.rs`, #162), saved as `side_view`); the panes get the rest. Status bar arrow: left click pins the tree or unpins, right click menu picks the view; Super+H pins the history and gives it the keyboard, then unpins. Alt held after Alt+traversal (`alt_traversal`; Alt release detected by evdev keycode, modifiers are from before the key) shows the tree over the pin without changing it: `floating: side` takes the column (history hidden meanwhile), `center` floats. Mouse in the column goes to the view shown (`side_areas`). History view rows (`HistoryPointer`, one for all screens; acts on press): title; `Save: full · session · none` (click a word: sets `history.mode`); Clear (click twice, the first asks); entries newest first, wheel scrolls (click restores with its group, hover `×` deletes it with its group)). With the keyboard (Super+H; any click on it; panes/tree click, unpin or Esc end it; `HISTORY_KEYS` makes `is_keybind` send plain keys to the root; the alt-traversal tree taking the column also ends it): Up/Down select, Enter restores, Delete removes. Its releases are taken only for presses it took (`HistoryPointer::taken`; the runner releases wl keys itself). Its border is always at least 1 px (`history_frame`; unframed: panel color), focused color with the keyboard, so taking it doesn't move rows; and the panes' focus rings draw unfocused (`HISTORY_KEYS` read in `NodeTree::window`).
- The whole world's root has no row (`view_rows`): its children are the top level; traversal (own rows) still reaches it.
- View root (any row): `NodeTree` view root for root-tree nodes, else `RootNodeApplet::view_path`. Double click / menu / Super+V / Alt+R; `‹ parent` row widens it.
- Menu (#103, `treeview::Menu`): New child/sibling ›, Make group, Set as view root, Deactivate, Close, Close with children; actions are `NodeAction`s routed to the owning holder. New program windows land via `wl_target`.
- Last row `+` (list id `None`, not in `TreeviewRow`s; centered over its own `TreeRow::background`, lit while hovered; pinned at the bottom, out of the list, when the rows don't all fit with it (`list_area`)): a click adds a project selector (`NewApplet::Projects`) as the view root's last child, a right click is the empty space's menu (New ›), a drop appends there.
- Deactivate (`NodeTree::deactivate`): stand-in `hibernated` main, woken on focus; wl tiles close their toplevel; native get `StandardEvent::Deactivate`; groups deactivate all inside.
- Drop on a row's top/bottom edge inserts a sibling (`drop_target`); `InsertInner` → `InsertChild` only by the holder owning the path's last node. A place that can't go where aimed (the path's node gone, or no running applet for a position inside it) appends (`start_place`). Only rows that fit whole are drawn and hit.

## Screens (#60)

- DRM: monitors placed by setting `displays` (#158, `.claude/SETTINGS.md`) in one scene, main first; window: `SONAMU_SCREENS=N` side by side, named `window-<i>`. Root gets `StandardEvent::Screens`; each screen has its own focus, view root, treeview state; inactive ones live in `screens`, swapped by `activate_screen`. Last clicked screen is active (keys). The pointer acts on the screen under it without activating it (#158): hover/scroll go to its treeview and panes (`inactive_screen_mouse`, `NodeTree::screen_mouse`; `StandardEvent::ScreenMouse` for `screen_windows` mains); a swipe makes it active until the swipe settles (`lent_from`), the wl keyboard staying put (no `update_wl_focus` meanwhile). Gap: focus rings show the lent screen as focused during the swipe.
- Each screen is a wl output (`sonamu_sar/CLAUDE.md`): layer surfaces, capture.
- Applets get `ScreenViews { sizes, active }`; may publish `screen_windows` (one per screen). Groups mirror screens in their tree (`set_screen_views`, `at_root_on`, `Treeview::screen_focus`).
- Each monitor's focus is saved (`.claude/SESSIONS.md`).
- Gaps: scale 1 (#164); preferred modes only (#165).

## Directories (#124)

`NodeHolder::directory` (group's, else runner cwd). `NodeRequest::GetDirectory` → `StandardEvent::Directory`; `set_directory` broadcasts. Gap: a placed applet keeps its old directory until it asks.
