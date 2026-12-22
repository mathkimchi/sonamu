use crate::{
    creatable_applet::CreatableNodularApplet,
    icons,
    nodular_applet::{
        NodeRequest, NodularAppletInitializer,
        group_applet::GroupApplet,
        history::{self, Closed},
        project_link, swipe,
        traversal::Traversal,
        treeview::{Menu, MenuItem, node_items},
    },
    session,
    standard_keybinds::standard_keybind_request,
    ui,
    ui::menu::MenuEvent,
    wl_surface_applet::WlSurfaceApplet,
};
use slotmap::SlotMap;
use sonamu_common::sap::packets::{AppIcon, Treeview};
use sonamu_common::{
    command::{self, NodeUid, Value, World},
    sap::{
        client_handle::ClientHandle,
        detached::{DetachedClient, DetachedTree, EMPTY_LABEL},
        packets::{
            AwaitedWl, NewWlSurface, NodeAction, SpawnPosition, StandardEvent, SwipeView,
            WlSurfaceId,
        },
        session::{SavedApplet, SavedTree, SavedWl},
    },
    settings::{self, ZoomOutView},
    utils::tree::{
        recursive_tree::RecursiveTreeNode,
        tree_node_path::TreeNodePath,
        world_tree::{Step, WorldTree, WorldTreePath},
    },
};
use sonamu_ui::{
    color::Color,
    display_units::{DisplayContainerSize, ToPx},
    text::Span,
    ui_element::{Image, Style, UIElement, UITree, font_size},
    ui_event::{KeySymbol, MouseEvent, MouseEventKind, PinchPhase, UIEvent},
};
use std::{
    cell::Cell,
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

#[derive(Debug, Clone, Copy)]
enum FocusIndex {
    /// Focus is at this node: inside its main if it has one (at its root unless the main's own focus is deeper),
    /// else the node itself (eg a container: the selector)
    Here,
    Child(usize),
}

slotmap::new_key_type! {
    /// Identifies a node, so requests from its applet still find it after it moves
    pub struct NodeId;
}

/// Starts the label of an inactive node's row in the treeview (after any `▾`/`▸`)
pub(crate) const INACTIVE_MARK: &str = "⏾ ";

/// Shows its main applet or the focused child
struct Node {
    /// For commands (`command::register`); kept when it moves to another world
    uid: NodeUid,
    /// Dropping it ends the applet. `None` for containers.
    main: Option<ClientHandle>,
    parent: Option<NodeId>,
    children: Vec<NodeId>,
    focus: FocusIndex,
    /// Last size sent to `main`
    size: Option<DisplayContainerSize>,
    /// The wl surface focus is on inside its main's inner tree, as last reported by the main
    inner_wl_focus: Option<WlSurfaceId>,
    /// Its main's inner tree is hidden in the treeview
    collapsed: bool,
    /// The child focus was last on (by id, so it survives siblings moving); shown by a container (no main) while
    /// it is focused itself. Not always still a child (`NodeTree::remembered_child` checks).
    last_child: Option<NodeId>,
    /// A restored wl client's tile (its main stands in) waiting for the client's toplevel
    awaiting: Option<AwaitedWl>,
    /// A restored wl client not started yet, or a deactivated applet (its main stands in); started when focused.
    /// Marked inactive in the treeview meanwhile.
    hibernated: Option<SavedApplet>,
    /// The last `StandardEvent::ScreenViews` sent to its main: its size on each screen, and the active one
    screen_views: Option<(Vec<Option<DisplayContainerSize>>, usize)>,
    /// Half width (`Super+F`, #144)
    half: bool,
    /// How far its children's strip is scrolled, in px (#144), and the width + gap it was laid out in
    scroll: Cell<(i32, i32)>,
    /// How far the last layout scrolled it, kept or not (for a swipe's ends)
    laid_scroll: Cell<i32>,
}
impl Node {
    fn new(main: Option<ClientHandle>, parent: Option<NodeId>) -> Self {
        Self {
            uid: NodeUid::new(),
            main,
            parent,
            children: Vec::new(),
            focus: FocusIndex::Here,
            size: None,
            inner_wl_focus: None,
            collapsed: false,
            last_child: None,
            awaiting: None,
            hibernated: None,
            screen_views: None,
            half: false,
            scroll: Cell::new((0, 0)),
            laid_scroll: Cell::new(0),
        }
    }
}

/// Runs an applet as a client whose requests are tagged with the given node
pub type SpawnClient = Box<dyn Fn(NodeId, NodularAppletInitializer) -> ClientHandle>;
/// Like `SpawnClient`, for a placed client that is already running
pub type AttachClient = Box<dyn Fn(NodeId, DetachedClient) -> ClientHandle>;

/// A tree of nodes held by a `NodeHolder` (eg the root's): every node's main is a client of the holder.
///
/// Only touched by the holder's thread; applets talk to it through `NodeRequest`s, tagged with their `NodeId`.
/// A request may come after its node went (its applet sent it before ending), and one sent by a main that was
/// replaced since is taken as the new main's: what a holder does with a request's id takes a node that is gone.
///
/// Kept by every method (`check_invariants`):
/// - the nodes are one tree: `root` has no parent, every other node is once among its parent's `children`;
/// - `FocusIndex::Child` is one of the node's children;
/// - `view_root` is a node;
/// - a wl surface's tile has a main (its `WlSurfaceApplet`), and shows no other surface;
/// - an `awaiting` or `hibernated` node has a main (its stand-in);
/// - `active_screen` is one of `screens`.
///
/// Whatever else holds a `NodeId` (`panes`, `screens`, `swipe`, `last_focus`, `Node::last_child`, the pointer
/// grab, the zoom-out view's state) may outlive its node, and is checked where it is read. A container (no main)
/// may be empty: nothing closes it but the user.
pub struct NodeTree {
    root: NodeId,
    nodes: SlotMap<NodeId, Node>,
    /// Which node shows each wl surface (its main is a `WlSurfaceApplet`)
    wl_surfaces: HashMap<WlSurfaceId, NodeId>,

    /// The whole tree is displayed at this size
    latest_size: Option<DisplayContainerSize>,
    /// What is on screen, from the last `update_layout`
    panes: Vec<Pane>,
    /// The pane a mouse button was pressed in; it gets the pointer until the release
    pointer_grab: Option<NodeId>,
    spawn_client: SpawnClient,
    attach_client: AttachClient,
    /// Where commands for its nodes go (`command::register`): the holder's thread
    world: World,
    /// Tells its nodes' world apart (`project_link::enter_world`)
    world_id: u64,
    /// Set when the tree changed in a way that needs a redraw
    damaged: bool,
    /// A standard keybind pressed on the selected node (in the treeview selector), for the holder to do as if from it
    keybind_request: Option<(NodeId, NodeRequest)>,

    /// Only its subtree is shown (panes and treeview), as if it were the root.
    /// Focus always stays inside it: when focus leaves, it widens to the ancestor that has the focus.
    view_root: NodeId,

    /// Every screen showing the tree, each with its own focus and view root (#60); only the root's has several.
    /// The active one's are the fields above (`latest_size`, `panes`, `view_root` and the nodes' focus),
    /// so its entry is stale.
    screens: Vec<Screen>,
    active_screen: usize,

    /// A swipe drawn between two of its nodes instead of the focus (#141)
    swipe: Option<TreeSwipe>,
    /// The node a swipe was passed into (its main's inner world has both ends), to stop it there
    swipe_sent_to: Option<NodeId>,

    /// The zoom-out view of the active screen (the others' are in `screens`)
    zoom: Zoom,
    /// A press in the zoom-out view, until its release (`zoom_button`)
    zoom_press: Option<ZoomPress>,
    /// A pane's right-click menu in the zoom-out view (`zoom_menu_mouse`)
    zoom_menu: Option<Menu<NodeId>>,
    /// What was chosen in it, for the holder to do (`take_zoom_action`)
    zoom_action: Option<(NodeId, NodeAction)>,
}

impl Drop for NodeTree {
    fn drop(&mut self) {
        for node in self.nodes.values() {
            unregister(node.uid);
        }
        project_link::forget_world(self.world_id);
    }
}

/// The node is gone: no more commands for it
fn unregister(uid: NodeUid) {
    command::unregister(uid);
    project_link::leave_world(uid);
}

/// A press in the zoom-out view (`NodeTree::zoom_button`)
#[derive(Clone, Copy)]
struct ZoomPress {
    /// The node it was on
    node: NodeId,
    from: [f64; 2],
    /// Where the pointer is now
    at: [f64; 2],
    /// Of the view
    size: DisplayContainerSize,
    /// How far dragging at its edges scrolled it (px, before scaling); the center stays
    scroll: [f32; 2],
    /// When `scroll` last moved
    tick: Instant,
}

/// Where a drag in the zoom-out view drops a node: beside another (`Before`/`After`), or as its child (`Below`)
#[derive(Clone, Copy, PartialEq, Eq)]
enum ZoomSide {
    Before,
    After,
    Below,
}

/// The zoom-out view springing between a node's view (its center) and the whole view (#145)
#[derive(Clone, Copy)]
struct ZoomAnim {
    started: Instant,
    /// Zooming out, else in
    out: bool,
    center: NodeId,
    /// Zoomed out at the tree's root (a group's overview, which draws it below its rows)
    at_root: bool,
}

/// The zoom-out view following 4 fingers (`SwipeView::zoom`) between `center`'s view and the view zoomed out at
/// `at` (`center` or a node holding it), `progress` (0 to 1) of the way out
#[derive(Clone, Copy)]
struct ZoomPreview {
    center: NodeId,
    at: NodeId,
    progress: f32,
}

/// A swipe between two nodes of the tree (`StandardEvent::Swipe`), drawn on the active screen
struct TreeSwipe {
    vertical: bool,
    from: NodeId,
    to: Option<NodeId>,
    progress: f32,
    /// What each end shows, from the last `update_layout`
    panes: [Vec<Pane>; 2],
    /// Siblings' parent, and how far each end scrolls its strip: the strip slides between them (#144)
    strip: Option<(NodeId, [i32; 2])>,
}

/// A screen's zoom-out view (#145): where it is centered, moved and scaled, and its animations (#169)
struct Zoom {
    /// Where focus last was below the root: the zoom-out view's center (`zoom_center`, #145)
    last_focus: NodeId,
    /// How far a scroll in the zoom-out view moved, until it steps (`zoom_scroll`)
    scrolled: [f64; 2],
    /// How far the free zoom-out view (`ZoomOutView::Free`) was moved: px (before scaling) and rows down, like
    /// `pan`
    free: ([f32; 2], f32),
    /// Where the pointer last was in the zoom-out view, which scaling keeps still (`zoom_motion`)
    pointer: Option<[f64; 2]>,
    /// While scaling around the pointer: where it is from the view's middle (px of the view), and the scale then
    anchor: Option<([f32; 2], f32)>,
    /// While 2 finger scrolling the free view: its speed (px before scaling a second), and when it last scrolled
    fling: Option<([f32; 2], Instant)>,
    /// The free view gliding on after the fingers lift: its speed, and when it last moved
    glide: Option<([f32; 2], Instant)>,
    /// The size the zoom-out view was last drawn at (`zoom_window`)
    drawn: Cell<Option<DisplayContainerSize>>,
    /// How much a pinch scales the zoom-out view (`zoom_pinch`), and what it was when the pinch began
    pinched: (f32, Option<f32>),
    /// The pinch scale springing to `pinched` (Ctrl+scroll, Shift+C): since when, and from what
    rescale: Option<(Instant, f32)>,
    /// The zoom-out view growing out of, or back into, a node's view
    anim: Option<ZoomAnim>,
    /// 4 fingers moving it instead; focus moves on its own when they lift, with no `anim`
    preview: Option<ZoomPreview>,
    /// Whether focus was at a node without a main (zoomed out) at the last `update_layout`, and at the root;
    /// `None` before it
    was_zoomed: Option<(bool, bool)>,
    /// The zoom-out view springing to its moved center: since when, and from how far off: px (before scaling) and
    /// rows down (rows are further apart than their views when zoomed out, by their titles), and px across for
    /// the center's row and those below only (a lateral move, to a sibling: the rows above stay)
    pan: Option<(Instant, [f32; 2], f32, f32)>,
    /// Panes sliding to where a drop or swap put them in the zoom-out view: since when, and from how far off (px,
    /// before scaling) per node and its occurrence (rows show a node more than once)
    moves: Option<(Instant, ZoomOccurrences<[f32; 2]>)>,
}

impl Default for Zoom {
    fn default() -> Self {
        Self {
            last_focus: NodeId::default(),
            scrolled: [0.0; 2],
            pinched: (1.0, None),
            rescale: None,
            free: ([0.0; 2], 0.0),
            drawn: Cell::new(None),
            pointer: None,
            anchor: None,
            fling: None,
            glide: None,
            anim: None,
            preview: None,
            was_zoomed: None,
            pan: None,
            moves: None,
        }
    }
}

/// A screen showing the tree, as it was left when another became active
struct Screen {
    size: Option<DisplayContainerSize>,
    panes: Vec<Pane>,
    /// The focused node, and whether focus is inside its main
    focus: (NodeId, bool),
    view_root: NodeId,
    zoom: Zoom,
}

/// A node shown on screen, at `rect` (`[x, y, width, height]`, border included) of the tree's area,
/// cut to `clip` (the strip it is in, #144)
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pane {
    node: NodeId,
    rect: [i32; 4],
    clip: [i32; 4],
    /// From the settings; 0 when unframed
    border: u32,
    /// Of its corners, from the settings; 0 when unframed
    radius: f32,
    /// Has a border and rounded corners: not the only pane (unless `always_frame`), and not a group
    framed: bool,
}
impl Pane {
    /// Inside the border; nothing if there is no room (a view smaller than its gaps has panes of negative size)
    fn inner_size(&self) -> DisplayContainerSize {
        let inside = |length: i32| {
            length
                .max(0)
                .cast_unsigned()
                .saturating_sub(2 * self.border)
        };
        DisplayContainerSize::new(inside(self.rect[2]), inside(self.rect[3]))
    }

    fn contains(&self, [x, y]: [f64; 2]) -> bool {
        let inside = |[left, top, width, height]: [i32; 4]| {
            let [left, top, width, height] = [left, top, width, height].map(f64::from);
            (left..left + width).contains(&x) && (top..top + height).contains(&y)
        };
        inside(self.rect) && inside(self.clip)
    }
}

/// Something per pane of the zoom-out view, by its node and occurrence (rows show a node more than once)
type ZoomOccurrences<T> = HashMap<(NodeId, usize), T>;

/// The zoom-out view's rows (`NodeTree::zoom_rows`): the center (`zoom_center`, else the focused node), its row,
/// and the rows' spacing (px)
struct ZoomRows {
    /// Each with the node focus is at for it
    rows: Vec<(NodeId, Vec<Pane>)>,
    center: NodeId,
    center_row: usize,
    step: i32,
}

/// The zoom-out view (`NodeTree::zoom_layout`), before its `scale`: its panes, center, and the box around the
/// center's column (`[x, y, width, height]`)
struct ZoomLayout {
    panes: Vec<Pane>,
    /// For each pane, the node focus is at for its row
    row_focus: Vec<NodeId>,
    center: NodeId,
    scale: f32,
    column: [f32; 4],
}

/// How `layout` lays out a swipe between its ends
#[derive(Clone, Copy)]
struct Slide {
    /// This strip scrolled this far instead, showing every child in sight (a swipe between siblings)
    fixed: Option<(NodeId, i32)>,
    /// How framed, 0 to 1: the gap, borders and corners are this much of the settings' (#159)
    frame: f32,
}
impl Slide {
    const NONE: Self = Self {
        fixed: None,
        frame: 1.0,
    };
}

/// How `push_panes` lays out strips
#[derive(Clone, Copy)]
struct Strips {
    /// Shown whole, scrolled to
    focus: NodeId,
    gap: i32,
    /// Keeps how far each strip is scrolled
    remember: bool,
    /// This strip scrolled this far instead, showing every child in sight (a swipe between siblings)
    fixed: Option<(NodeId, i32)>,
    /// Every child of the last strip, in sight or not, unclipped (the zoom-out view, #145)
    whole: bool,
}

impl NodeTree {
    pub fn new(
        root: NodularAppletInitializer,
        spawn_client: SpawnClient,
        attach_client: AttachClient,
        world: World,
    ) -> Self {
        Self::with_root(spawn_client, attach_client, world, |tree| {
            tree.insert_node(None, root)
        })
    }

    /// A tree of placed clients (eg a group's contents)
    pub fn from_detached(
        root: DetachedTree,
        spawn_client: SpawnClient,
        attach_client: AttachClient,
        world: World,
    ) -> Self {
        Self::with_root(spawn_client, attach_client, world, |tree| {
            tree.attach_subtree(None, root)
        })
    }

    /// A saved tree, made again (`session::restore`)
    pub fn restore(
        root: SavedTree,
        spawn_client: SpawnClient,
        attach_client: AttachClient,
        world: World,
    ) -> Self {
        Self::with_root(spawn_client, attach_client, world, |tree| {
            tree.restore_subtree(None, root)
        })
    }

    fn with_root(
        spawn_client: SpawnClient,
        attach_client: AttachClient,
        world: World,
        insert_root: impl FnOnce(&mut Self) -> NodeId,
    ) -> Self {
        let mut tree = Self {
            root: NodeId::default(),
            nodes: SlotMap::with_key(),
            wl_surfaces: HashMap::new(),
            latest_size: None,
            panes: Vec::new(),
            pointer_grab: None,
            spawn_client,
            attach_client,
            world,
            world_id: {
                static NEXT: AtomicU64 = AtomicU64::new(0);
                NEXT.fetch_add(1, Ordering::Relaxed)
            },
            damaged: true,
            keybind_request: None,
            view_root: NodeId::default(),
            screens: Vec::new(),
            active_screen: 0,
            swipe: None,
            swipe_sent_to: None,
            zoom: Zoom::default(),
            zoom_press: None,
            zoom_menu: None,
            zoom_action: None,
        };
        tree.root = insert_root(&mut tree);
        tree.view_root = tree.root;
        tree.screens.push(Screen {
            size: None,
            panes: Vec::new(),
            focus: (tree.root, false),
            view_root: tree.root,
            zoom: Zoom::default(),
        });
        tree
    }

    /// What its world is to `project_link` (whose parent its holder sets)
    pub const fn world_id(&self) -> u64 {
        self.world_id
    }

    pub const fn root(&self) -> NodeId {
        self.root
    }

    /// Its commands come to this world; its main hears its uid
    fn register(&self, id: NodeId) {
        let node = &self.nodes[id];
        command::register(node.uid, self.world.clone());
        project_link::enter_world(node.uid, self.world_id);
        if let Some(main) = &node.main {
            main.send_event(StandardEvent::NodeUid(node.uid));
        }
    }

    pub fn uid(&self, id: NodeId) -> NodeUid {
        self.nodes[id].uid
    }

    pub fn node_by_uid(&self, uid: NodeUid) -> Option<NodeId> {
        self.nodes
            .iter()
            .find_map(|(id, node)| (node.uid == uid).then_some(id))
    }

    /// Whether the tree changed since the last call
    pub const fn take_damage(&mut self) -> bool {
        std::mem::replace(&mut self.damaged, false)
    }

    pub const fn damage(&mut self) {
        self.damaged = true;
    }

    /// What was chosen in the zoom-out view's right-click menu, since the last call
    pub const fn take_zoom_action(&mut self) -> Option<(NodeId, NodeAction)> {
        self.zoom_action.take()
    }

    /// A standard keybind pressed on a node with no main, since the last call
    pub const fn take_keybind_request(&mut self) -> Option<(NodeId, NodeRequest)> {
        self.keybind_request.take()
    }

    fn insert_node(
        &mut self,
        parent: Option<NodeId>,
        initializer: NodularAppletInitializer,
    ) -> NodeId {
        self.insert_node_with_uid(parent, None, initializer)
    }

    /// Like `insert_node`, the node keeping `uid` if given
    fn insert_node_with_uid(
        &mut self,
        parent: Option<NodeId>,
        uid: Option<NodeUid>,
        initializer: NodularAppletInitializer,
    ) -> NodeId {
        let spawn_client = &self.spawn_client;
        let id = self.nodes.insert_with_key(|id| Node {
            uid: uid.unwrap_or_default(),
            ..Node::new(Some(spawn_client(id, initializer)), parent)
        });
        self.register(id);
        self.send_initial_size(id);
        sonamu_script::emit("open", vec![Value::Node(self.nodes[id].uid)]);
        id
    }

    /// Attaches the tree's clients under `parent` (not added to its children), with new ids
    fn attach_subtree(&mut self, parent: Option<NodeId>, tree: DetachedTree) -> NodeId {
        let attach_client = &self.attach_client;
        let id = self.nodes.insert_with_key(|id| Node {
            hibernated: tree.hibernated,
            awaiting: tree.awaiting,
            inner_wl_focus: tree.inner_wl_focus,
            uid: tree.uid.unwrap_or_default(),
            ..Node::new(tree.main.map(|main| attach_client(id, main)), parent)
        });
        self.register(id);
        self.send_initial_size(id);
        if let Some(surface_id) = tree.wl_surface {
            self.wl_surfaces.insert(surface_id, id);
        }
        for child in tree.children {
            let child = self.attach_subtree(Some(id), child);
            self.nodes[id].children.push(child);
        }
        id
    }

    /// Makes the saved node and its descendants under `parent` (not added to its children),
    /// all hibernating until focused
    fn restore_subtree(&mut self, parent: Option<NodeId>, mut saved: SavedTree) -> NodeId {
        // a split, saved before they were removed: a container of its panes
        if let Some(SavedApplet::Spawner {
            name,
            inner: Some(inner),
            ..
        }) = &mut saved.main
            && name == "split"
        {
            let inner = std::mem::take(&mut **inner);
            let panes = if inner.main.is_some() {
                vec![inner]
            } else {
                inner.children
            };
            saved.main = None;
            saved.children.splice(0..0, panes);
        }
        let hibernated = saved.main.clone();
        let main = saved.main.map(session::hibernate);
        let spawn_client = &self.spawn_client;
        let id = self.nodes.insert_with_key(|id| Node {
            hibernated,
            half: saved.half,
            uid: saved.id.unwrap_or_default(),
            ..Node::new(
                main.map(|initializer| spawn_client(id, initializer)),
                parent,
            )
        });
        self.register(id);
        self.send_initial_size(id);
        for child in saved.children {
            let child = self.restore_subtree(Some(id), child);
            self.nodes[id].children.push(child);
        }
        id
    }

    /// What to restore on the next start.
    /// Nodes whose main isn't saved (eg the help) are left out, their children taking their place.
    pub fn save(&self) -> SavedTree {
        let mut saved = self.save_subtree(self.root);
        match saved.len() {
            1 => saved.pop().unwrap(),
            _ => SavedTree {
                id: Some(self.uid(self.root)),
                main: None,
                children: saved,
                ..SavedTree::default()
            },
        }
    }

    /// The node, or its children if it is left out
    fn save_subtree(&self, id: NodeId) -> Vec<SavedTree> {
        let node = &self.nodes[id];
        let children: Vec<_> = node
            .children
            .iter()
            .flat_map(|&child| self.save_subtree(child))
            .collect();
        let main = match &node.main {
            // a stand-in may not have published what it saves yet
            Some(main) => match node
                .hibernated
                .clone()
                .or_else(|| main.get_treeview().saved)
            {
                Some(saved) => Some(saved),
                None => return children,
            },
            None => None,
        };
        vec![SavedTree {
            id: Some(node.uid),
            main,
            children,
            half: node.half,
            ..SavedTree::default()
        }]
    }

    /// Restored wl clients waiting for their toplevel, in this tree and inside its mains (eg groups)
    pub fn awaiting_wl(&self) -> Vec<AwaitedWl> {
        self.nodes
            .values()
            .flat_map(|node| {
                let inner = node
                    .main
                    .as_ref()
                    .map_or_default(|main| main.get_treeview().awaiting_wl);
                node.awaiting.clone().into_iter().chain(inner)
            })
            .collect()
    }

    /// Gives the surface to the restored tile awaiting it, by its pid, else its app id
    /// (eg a browser's window comes from its running instance, not the process the tile started).
    /// A tile inside a main (eg a group) is given it by the main. `Err` if none awaits it.
    pub fn claim_wl_surface(&mut self, surface: NewWlSurface) -> Result<(), Box<NewWlSurface>> {
        let matches = |awaited: &AwaitedWl, by_pid: bool| {
            if by_pid {
                surface.pid == Some(awaited.pid)
            } else {
                awaited.app_id.is_some() && awaited.app_id == surface.app_id
            }
        };
        for by_pid in [true, false] {
            let own = self.nodes.iter().find_map(|(id, node)| {
                node.awaiting
                    .as_ref()
                    .is_some_and(|awaited| matches(awaited, by_pid))
                    .then_some(id)
            });
            if let Some(id) = own {
                self.fill_awaiting(id, surface);
                return Ok(());
            }
            let inside = self.nodes.iter().find_map(|(id, node)| {
                node.main
                    .as_ref()
                    .is_some_and(|main| {
                        main.get_treeview()
                            .awaiting_wl
                            .iter()
                            .any(|awaited| matches(awaited, by_pid))
                    })
                    .then_some(id)
            });
            if let Some(id) = inside {
                return match self.try_send_event(id, StandardEvent::WlSurfaceRegistered(surface)) {
                    Ok(()) => Ok(()),
                    // its main has ended (eg it panicked) with a tile still awaiting inside
                    Err(StandardEvent::WlSurfaceRegistered(surface)) => Err(Box::new(surface)),
                    Err(_) => unreachable!("the event is given back as is"),
                };
            }
        }
        Err(Box::new(surface))
    }

    /// The tile shows the surface in place of the applet standing in for it
    fn fill_awaiting(&mut self, id: NodeId, surface: NewWlSurface) {
        let surface_id = surface.surface_id;
        self.set_main(id, WlSurfaceApplet::get_boxed_initiator(surface));
        self.wl_surfaces.insert(surface_id, id);
        self.nodes[id].awaiting = None;
    }

    /// Runs `initializer` as the node's main, in place of the one it has (which ends); what the node knew of
    /// that one goes with it
    fn set_main(&mut self, id: NodeId, initializer: NodularAppletInitializer) {
        let main = (self.spawn_client)(id, initializer);
        let node = &mut self.nodes[id];
        main.send_event(StandardEvent::NodeUid(node.uid));
        node.main = Some(main);
        node.inner_wl_focus = None;
        // so the new applet gets its size
        node.size = None;
        node.screen_views = None;
        self.send_initial_size(id);
        // the old main's, if it was a wl tile
        self.wl_surfaces.retain(|_, node_id| *node_id != id);
        self.damaged = true;
    }

    /// Detaches every node; the tree can't be used after
    pub fn detach_all(&mut self) -> DetachedTree {
        self.detach_subtree(self.root)
    }

    /// Detaches the node and its descendants (already removed from its parent's children)
    fn detach_subtree(&mut self, id: NodeId) -> DetachedTree {
        let node = self.nodes.remove(id).unwrap();
        let wl_surface = self.wl_surface_of(id);
        if let Some(surface_id) = wl_surface {
            self.wl_surfaces.remove(&surface_id);
        }
        DetachedTree {
            main: node.main.map(ClientHandle::detach),
            wl_surface,
            hibernated: node.hibernated,
            awaiting: node.awaiting,
            inner_wl_focus: node.inner_wl_focus,
            uid: Some(node.uid),
            children: node
                .children
                .into_iter()
                .map(|child| self.detach_subtree(child))
                .collect(),
        }
    }

    /// The wl surface the node's main (a `WlSurfaceApplet`) shows
    fn wl_surface_of(&self, id: NodeId) -> Option<WlSurfaceId> {
        self.wl_surfaces
            .iter()
            .find_map(|(&surface_id, &node_id)| (node_id == id).then_some(surface_id))
    }

    /// A guess until `update_layout` shows it: the whole tree's size
    fn send_initial_size(&mut self, id: NodeId) {
        if let Some(size) = self.latest_size {
            self.resize(id, size);
        }
    }

    fn resize(&mut self, id: NodeId, size: DisplayContainerSize) {
        let node = &mut self.nodes[id];
        if node.size != Some(size) {
            node.size = Some(size);
            if let Some(main) = &node.main {
                main.send_event(StandardEvent::UIEvent(UIEvent::WindowResized(size)));
            }
        }
    }

    pub fn send_event(&self, id: NodeId, event: StandardEvent) {
        if let Some(main) = self.nodes.get(id).and_then(|node| node.main.as_ref()) {
            main.send_event(event);
        }
    }

    /// Gives the event back if the node has no running applet to send it to
    /// (containers have none, and an applet may have ended, eg by panicking)
    #[expect(
        clippy::result_large_err,
        reason = "the error is just the event, as big as what was passed in"
    )]
    pub fn try_send_event(&self, id: NodeId, event: StandardEvent) -> Result<(), StandardEvent> {
        match self.nodes.get(id).and_then(|node| node.main.as_ref()) {
            Some(main) => main.try_send_event(event),
            None => Err(event),
        }
    }

    pub fn contains_node(&self, id: NodeId) -> bool {
        self.nodes.contains_key(id)
    }

    /// The node at `path` of the node tree
    pub fn node_at(&self, path: &TreeNodePath) -> Option<NodeId> {
        let mut id = self.root;
        for &index in &path.0 {
            id = *self.nodes[id].children.get(index)?;
        }
        Some(id)
    }

    /// The deepest node along `path`, and whether it is the node at `path`
    pub fn closest_node_at(&self, path: &TreeNodePath) -> (NodeId, bool) {
        let mut id = self.root;
        for &index in &path.0 {
            let Some(&child) = self.nodes[id].children.get(index) else {
                return (id, false);
            };
            id = child;
        }
        (id, true)
    }

    /// The node's path in the node tree, `None` if it isn't in the tree
    pub fn path_of(&self, id: NodeId) -> Option<TreeNodePath> {
        let mut indices = Vec::new();
        let mut child = id;
        while let Some(parent) = self.nodes.get(child)?.parent {
            indices.push(self.child_index(parent, child));
            child = parent;
        }
        indices.reverse();
        Some(TreeNodePath(indices))
    }

    fn child_index(&self, parent: NodeId, child: NodeId) -> usize {
        self.nodes[parent]
            .children
            .iter()
            .position(|&id| id == child)
            .unwrap()
    }

    /// Takes the node out with its children.
    /// If it was its parent's focused child, the parent becomes focused.
    ///
    /// `None` for the root or a node not in the tree.
    ///
    /// # Panics
    ///
    /// If called while the loop is dispatching a request from one of the plucked applets.
    pub fn pluck(&mut self, id: NodeId) -> Option<DetachedTree> {
        let parent_id = self.nodes.get(id)?.parent?;
        let index = self.child_index(parent_id, id);
        if self.splice_child(parent_id, index, &[]) {
            self.selected(parent_id);
        }
        self.damaged = true;
        if self.contains(id, self.view_root) {
            self.view_root = parent_id;
        }
        Some(self.detach_subtree(id))
    }

    /// Puts `replacement` where the parent's child at `index` is (none: just takes it out). Focus stays on its
    /// node, or goes to the parent if it was under that child: whether it was.
    fn splice_child(&mut self, parent: NodeId, index: usize, replacement: &[NodeId]) -> bool {
        let parent = &mut self.nodes[parent];
        parent
            .children
            .splice(index..=index, replacement.iter().copied());
        let was_focused = matches!(parent.focus, FocusIndex::Child(focused) if focused == index);
        parent.focus = match parent.focus {
            _ if was_focused => FocusIndex::Here,
            FocusIndex::Child(focused) if focused > index => {
                FocusIndex::Child(focused + replacement.len() - 1)
            }
            focus => focus,
        };
        was_focused
    }

    /// Whether `descendant` is `ancestor` or below it
    fn contains(&self, ancestor: NodeId, descendant: NodeId) -> bool {
        let mut id = Some(descendant);
        while let Some(current) = id {
            if current == ancestor {
                return true;
            }
            id = self.nodes.get(current).and_then(|node| node.parent);
        }
        false
    }

    /// Toggles the node between half and full width (`Super+F`, #144)
    pub fn toggle_half(&mut self, id: NodeId) {
        if let Some(node) = self.nodes.get_mut(id) {
            node.half = !node.half;
            self.damaged = true;
        }
    }

    /// Swaps the node with the sibling `shift` places over; does nothing if there is none
    pub fn swap_sibling(&mut self, id: NodeId, shift: isize) {
        let Some(parent_id) = self.nodes.get(id).and_then(|node| node.parent) else {
            return;
        };
        let index = self.child_index(parent_id, id);
        let Some(other) = index
            .checked_add_signed(shift)
            .filter(|&other| other < self.nodes[parent_id].children.len())
        else {
            return;
        };
        let parent = &mut self.nodes[parent_id];
        parent.children.swap(index, other);
        // focus follows its node
        if let FocusIndex::Child(focused) = &mut parent.focus {
            if *focused == index {
                *focused = other;
            } else if *focused == other {
                *focused = index;
            }
        }
        self.damaged = true;
    }

    /// Moves the node, with its children, beside `target` or after `target`'s remembered child (`Below`); focus and
    /// remembered children stay on their nodes. Neither may be the root, nor `target` inside the node.
    fn move_node(&mut self, id: NodeId, target: NodeId, side: ZoomSide) {
        let old_parent = self.nodes[id].parent.expect("not the root");
        let old_index = self.child_index(old_parent, id);
        // the zoom-out view moves nodes below the focused one, so focus isn't under it
        self.splice_child(old_parent, old_index, &[]);
        let (parent, index) = if side == ZoomSide::Below {
            let index = self
                .remembered_child(target)
                .map_or(0, |child| self.child_index(target, child) + 1);
            (target, index)
        } else {
            let parent = self.nodes[target].parent.expect("not the root");
            let index = self.child_index(parent, target);
            (parent, index + usize::from(side == ZoomSide::After))
        };
        let new = &mut self.nodes[parent];
        new.children.insert(index, id);
        if let FocusIndex::Child(focused) = &mut new.focus
            && *focused >= index
        {
            *focused += 1;
        }
        self.nodes[id].parent = Some(parent);
        self.damaged = true;
    }

    /// Puts `new` where `old` is among the parent's children, remembered like it was (or makes it the root)
    fn replace_child(&mut self, parent: Option<NodeId>, old: NodeId, new: NodeId) {
        match parent {
            Some(parent) => {
                let index = self.child_index(parent, old);
                let parent = &mut self.nodes[parent];
                parent.children[index] = new;
                if parent.last_child == Some(old) {
                    parent.last_child = Some(new);
                }
            }
            None => self.root = new,
        }
    }

    /// Replaces the node and its descendants with a node whose applet is made from them (eg a group).
    /// The new node takes its place, focused itself. Returns it.
    pub fn wrap(
        &mut self,
        id: NodeId,
        wrapper: impl FnOnce(DetachedTree) -> NodularAppletInitializer,
    ) -> Option<NodeId> {
        let node = self.nodes.get(id)?;
        let parent = node.parent;
        let had_view_root = self.contains(id, self.view_root);
        let subtree = self.detach_subtree(id);
        let new = self.insert_node(parent, wrapper(subtree));
        self.replace_child(parent, id, new);
        if had_view_root {
            self.view_root = new;
        }
        self.damaged = true;
        Some(new)
    }

    /// Replaces the node with `tree` (eg a group's contents); the node's children move under the tree's root.
    /// The tree goes under the root if the node is gone.
    ///
    /// A container root (no main, like a group's) is dropped, its children taking its place,
    /// unless it would leave the tree without a root.
    pub fn unwrap(&mut self, id: NodeId, tree: DetachedTree) {
        let Some(node) = self.nodes.get(id) else {
            self.place(self.root, SpawnPosition::AppendChild, tree);
            return;
        };
        let parent = node.parent;
        self.record_dissolved(id, &tree);
        let was_focused = self.focused_node() == id;
        let new = self.attach_subtree(parent, tree);
        self.replace_child(parent, id, new);
        if self.view_root == id {
            self.view_root = new;
        }
        let old = self.nodes.remove(id).unwrap();
        unregister(old.uid);
        for &child in &old.children {
            self.nodes[child].parent = Some(new);
        }
        self.nodes[new].children.extend(old.children);
        self.wl_surfaces.retain(|_, node_id| *node_id != id);
        self.damaged = true;

        let node = &self.nodes[new];
        if node.main.is_some() {
            return;
        }
        let children = node.children.clone();
        match (node.parent, children.as_slice()) {
            (Some(_), _) => {
                self.close(new);
            }
            (None, &[only]) => {
                if let Some(removed) = self.nodes.remove(new) {
                    unregister(removed.uid);
                }
                self.nodes[only].parent = None;
                self.root = only;
                if self.view_root == new {
                    self.view_root = only;
                }
            }
            // the tree needs a root
            (None, _) => {}
        }
        if was_focused && let Some(&first) = children.first() {
            self.focus(first, false);
        }
    }

    /// Adds the tree as the parent's child at `position` (the root's if the parent is gone) and focuses it
    pub fn place(&mut self, parent: NodeId, position: SpawnPosition, tree: DetachedTree) -> NodeId {
        // eg it closed while its applet was being asked to place
        let (parent, position) = self.child_target(self.live_or_root(parent), position);
        let id = self.attach_subtree(Some(parent), tree);
        let children = &mut self.nodes[parent].children;
        match position {
            SpawnPosition::InsertChild { child_index } if child_index < children.len() => {
                children.insert(child_index, id);
            }
            _ => children.push(id),
        }
        self.focus(id, true);
        id
    }

    /// Points every ancestor's focus down to the node, without changing the node's own focus
    fn focus_node(&mut self, id: NodeId) {
        if id != self.root {
            self.zoom.last_focus = id;
        }
        let mut child = id;
        while let Some(parent) = self.nodes[child].parent {
            let index = self.child_index(parent, child);
            let parent_node = &mut self.nodes[parent];
            parent_node.focus = FocusIndex::Child(index);
            parent_node.last_child = Some(child);
            child = parent;
        }
        self.damaged = true;
    }

    /// Focuses what `path` of the treeview points at: the node itself if the path ends at it,
    /// otherwise inside its main, which is asked to focus the rest of the path
    pub fn focus_path(&mut self, path: &WorldTreePath) {
        let (node_path, inner) = path.split_world();
        let Some(id) = self.node_at(&node_path) else {
            return;
        };
        self.focus(id, true);
        // so the path inside goes to the woken applet
        self.wake_focused();
        match inner {
            Some(inner) => self.send_event(id, StandardEvent::Focus(inner)),
            None => self.selected(id),
        }
    }

    /// Focus ends at the node itself: its main goes to its root (eg a group shows its overview)
    fn selected(&self, id: NodeId) {
        if let Some(main) = &self.nodes[id].main {
            main.send_event(StandardEvent::Focus(WorldTreePath::root()));
        }
    }

    /// Returns `None` if `parent` isn't in the tree (eg it closed since)
    pub fn add_child(
        &mut self,
        parent: NodeId,
        initializer: NodularAppletInitializer,
    ) -> Option<NodeId> {
        self.add_child_at(parent, SpawnPosition::AppendChild, initializer)
    }

    /// Like `add_child`, at `position` among the parent's children
    pub fn add_child_at(
        &mut self,
        parent: NodeId,
        position: SpawnPosition,
        initializer: NodularAppletInitializer,
    ) -> Option<NodeId> {
        if !self.nodes.contains_key(parent) {
            return None;
        }
        let (parent, position) = self.child_target(parent, position);
        let id = self.insert_node(Some(parent), initializer);
        let children = &mut self.nodes[parent].children;
        match position {
            SpawnPosition::InsertChild { child_index } if child_index < children.len() => {
                children.insert(child_index, id);
                // focus stays on its node
                if let FocusIndex::Child(focused) = &mut self.nodes[parent].focus
                    && *focused >= child_index
                {
                    *focused += 1;
                }
            }
            _ => children.push(id),
        }
        self.damaged = true;
        Some(id)
    }

    /// Where a child of `parent` at `position` goes. A node holding its children never gets one:
    /// it goes right after it (eg one its hibernating or dissolving group gave back).
    fn child_target(&self, parent: NodeId, position: SpawnPosition) -> (NodeId, SpawnPosition) {
        if !self.holds_children(parent) {
            return (parent, position);
        }
        if self.nodes[parent].parent.is_none() {
            log::warn!("A child of the root, which holds its children");
        }
        self.spawn_target(parent, true)
    }

    /// Where something added at the node goes: as its last child, or if `sibling`, right after it
    /// (as the root has no siblings, it gets a child instead; so does a node that is gone, which adds nothing)
    pub fn spawn_target(&self, id: NodeId, sibling: bool) -> (NodeId, SpawnPosition) {
        let parent = self.nodes.get(id).and_then(|node| node.parent);
        match parent.filter(|_| sibling) {
            Some(parent) => (
                parent,
                SpawnPosition::InsertChild {
                    child_index: self.child_index(parent, id) + 1,
                },
            ),
            None => (id, SpawnPosition::AppendChild),
        }
    }

    /// The node and its descendants, parents first
    pub fn subtree(&self, id: NodeId) -> Vec<NodeId> {
        let mut ids = vec![id];
        let mut index = 0;
        while let Some(&next) = ids.get(index) {
            ids.extend(&self.nodes[next].children);
            index += 1;
        }
        ids
    }

    /// Panics unless the tree is consistent (see `NodeTree`)
    #[cfg(test)]
    pub fn check_invariants(&self) {
        assert!(
            self.nodes[self.root].parent.is_none(),
            "the root has a parent"
        );
        let mut seen = std::collections::HashSet::new();
        let mut stack = vec![self.root];
        while let Some(id) = stack.pop() {
            assert!(seen.insert(id), "{id:?} is reachable twice");
            let node = &self.nodes[id];
            for &child in &node.children {
                assert_eq!(self.nodes[child].parent, Some(id), "{child:?}'s parent");
            }
            if let FocusIndex::Child(index) = node.focus {
                assert!(index < node.children.len(), "{id:?} focuses child {index}");
            }
            stack.extend(&node.children);
        }
        assert_eq!(seen.len(), self.nodes.len(), "nodes outside the tree");
        assert!(self.nodes.contains_key(self.view_root), "view root gone");
        let mut tiles = std::collections::HashSet::new();
        for (surface, &id) in &self.wl_surfaces {
            let tile = self.nodes.get(id);
            assert!(
                tile.is_some_and(|node| node.main.is_some()),
                "{surface:?}'s tile gone"
            );
            assert!(tiles.insert(id), "{id:?} shows two surfaces");
        }
        for (id, node) in &self.nodes {
            assert!(
                node.main.is_some() || (node.awaiting.is_none() && node.hibernated.is_none()),
                "{id:?} stands in without a main"
            );
        }
        assert!(self.active_screen < self.screens.len(), "no active screen");
    }

    /// Stops the node's applet, leaving the node inactive like a restored wl tile, until it is focused:
    /// a wl client is asked to close its toplevel, a native applet stops what it holds (eg its inner tree's wl
    /// clients, `StandardEvent::Deactivate`) and is dropped. Does nothing if it has no saved form, or is still
    /// starting. Focus on it moves to its parent, or it would wake right away.
    pub fn deactivate(&mut self, id: NodeId) {
        let node = &self.nodes[id];
        if node.hibernated.is_some() {
            return;
        }
        let Some(treeview) = node.main.as_ref().map(ClientHandle::get_treeview) else {
            return;
        };
        let stand_in = match treeview.saved {
            Some(SavedApplet::Wl(_)) if self.wl_surface_of(id).is_none() => return,
            Some(saved @ SavedApplet::Wl(_)) => {
                // a wl tile asks its client, without asking its node to close
                self.send_event(
                    id,
                    StandardEvent::CloseRequest {
                        with_children: false,
                    },
                );
                saved
            }
            Some(mut saved) => {
                self.send_event(id, StandardEvent::Deactivate);
                // a link's project is saved to the store, to be loaded from there when it wakes
                project_link::flush(&mut saved);
                saved
            }
            None => return,
        };
        self.set_main(id, session::hibernate(stand_in.clone()));
        self.nodes[id].hibernated = Some(stand_in);
        if self.focused_node() == id
            && let Some(parent) = self.nodes[id].parent
        {
            self.focus(parent, false);
        }
    }

    /// Stops what every node's applet holds, before the tree is dropped (its holder is deactivated)
    pub fn deactivate_all(&mut self) {
        for (id, node) in &self.nodes {
            // a stand-in (hibernated) has nothing to stop
            if let Some(main) = &node.main
                && node.hibernated.is_none()
            {
                main.send_event(if self.wl_surface_of(id).is_some() {
                    StandardEvent::CloseRequest {
                        with_children: false,
                    }
                } else {
                    StandardEvent::Deactivate
                });
            }
        }
    }

    /// Adds a tile for the surface as the parent's last child, and focuses inside it (so it's shown and gets keys)
    pub fn add_wl_surface(&mut self, parent: NodeId, surface: NewWlSurface) {
        self.add_wl_surface_at(parent, SpawnPosition::AppendChild, surface);
    }

    /// Like `add_wl_surface`, at `position` among the parent's children; the root's last if the parent is gone
    /// (eg it closed while its applet was giving the surface back), so the window isn't lost
    pub fn add_wl_surface_at(
        &mut self,
        parent: NodeId,
        position: SpawnPosition,
        surface: NewWlSurface,
    ) {
        let (parent, position) = if self.nodes.contains_key(parent) {
            (parent, position)
        } else {
            (self.root, SpawnPosition::AppendChild)
        };
        let surface_id = surface.surface_id;
        if let Some(id) = self.add_child_at(
            parent,
            position,
            WlSurfaceApplet::get_boxed_initiator(surface),
        ) {
            self.wl_surfaces.insert(surface_id, id);
            self.focus(id, true);
        }
    }

    /// Focuses the node: where its applet's focus is if `inner`, else at the applet's root.
    /// Does nothing if it is gone (eg its applet asked while it closed).
    pub fn focus(&mut self, id: NodeId, inner: bool) {
        if !self.nodes.contains_key(id) {
            return;
        }
        self.focus_node(id);
        self.nodes[id].focus = FocusIndex::Here;
        if !inner {
            self.selected(id);
        }
    }

    /// Nodes with a main, which may hold more of the tree inside
    pub fn with_main(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.nodes
            .iter()
            .filter(|(_, node)| node.main.is_some())
            .map(|(id, _)| id)
    }

    pub fn has_main(&self, id: NodeId) -> bool {
        self.nodes.get(id).is_some_and(|node| node.main.is_some())
    }

    /// The wl surface focus is on inside the node's main, as reported by it
    pub fn set_inner_wl_focus(&mut self, id: NodeId, surface_id: Option<WlSurfaceId>) {
        if let Some(node) = self.nodes.get_mut(id) {
            node.inner_wl_focus = surface_id;
        }
    }

    /// Views only the focused node's subtree, or everything if it's already the view root
    pub fn toggle_view_root(&mut self) {
        let focused = self.focused_node();
        self.view_root = if focused == self.view_root {
            self.root
        } else {
            focused
        };
        self.damaged = true;
    }

    /// The node at `path` (or the deepest one along it) as the view root
    pub fn set_view_root(&mut self, path: &TreeNodePath) {
        self.view_root = self.closest_node_at(path).0;
        self.damaged = true;
    }

    /// Widens the view root if focus left it. Run after each batch of changes.
    pub fn update_view_root(&mut self) {
        // every edit keeps it a node; just in case
        let old = self.live_or_root(self.view_root);
        self.view_root = old;
        let focused = self.focused_node();
        // eg traversing to the parent past it
        while !self.contains(self.view_root, focused)
            && let Some(parent) = self.nodes[self.view_root].parent
        {
            self.view_root = parent;
        }
        if self.view_root != old {
            self.damaged = true;
        }
    }

    /// The screen's view root (as of the last `update_layout` for an inactive one)
    fn screen_view_root(&self, screen: usize) -> NodeId {
        if screen == self.active_screen {
            return self.view_root;
        }
        self.screens
            .get(screen)
            .map_or(self.root, |screen| self.live_or_root(screen.view_root))
    }

    /// The node, or the root if it is gone (eg what a screen was left showing)
    fn live_or_root(&self, id: NodeId) -> NodeId {
        if self.nodes.contains_key(id) {
            id
        } else {
            self.root
        }
    }

    /// The screen's view root's path in the node tree
    pub fn view_root_path(&self, screen: usize) -> TreeNodePath {
        self.path_of(self.screen_view_root(screen))
            .unwrap_or_else(TreeNodePath::new_root)
    }

    /// The screen's view root's parent: its path and label
    pub fn view_parent(&self, screen: usize) -> Option<(TreeNodePath, String)> {
        let parent = self.nodes[self.screen_view_root(screen)].parent?;
        Some((self.path_of(parent)?, self.label(parent)))
    }

    /// Where the screen's focus is: `get_focus_path` for the active one,
    /// else the node it was left on, and inside it the applet's focus on that screen if it has one per screen
    pub fn screen_focus_path(&self, screen: usize) -> WorldTreePath {
        if screen == self.active_screen {
            return self.get_focus_path();
        }
        let Some(&Screen {
            focus: (id, inner), ..
        }) = self.screens.get(screen)
        else {
            return WorldTreePath::root();
        };
        let mut path =
            WorldTreePath::from_tree_path(&self.path_of(id).unwrap_or_else(TreeNodePath::new_root));
        if inner && let Some(main) = self.nodes.get(id).and_then(|node| node.main.as_ref()) {
            let treeview = main.get_treeview();
            if treeview.screen_windows
                && let Some(focus) = treeview.screen_focus.get(screen)
            {
                path.push_inner(focus);
            }
        }
        path
    }

    /// The uids of the node the screen's focus is on and its ancestors, after those of focus inside its main
    /// (eg a group's) if focus is inside it (#158)
    pub fn screen_focus_uids(&self, screen: usize) -> Vec<NodeUid> {
        let id = self.screen_focused_node(screen);
        let inner = if screen == self.active_screen {
            self.is_inner(id)
        } else {
            self.screens.get(screen).is_some_and(|shown| shown.focus.1)
        };
        let mut uids = match &self.nodes[id].main {
            Some(main) if inner => main
                .get_treeview()
                .screen_focus_uids
                .get(screen)
                .cloned()
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let mut node = Some(id);
        while let Some(id) = node {
            uids.push(self.nodes[id].uid);
            node = self.nodes[id].parent;
        }
        uids
    }

    /// Focuses, on the screen, the first node of `chain` (a node's uid, then its ancestors') in the tree;
    /// its main is asked to focus the ones before it (#158)
    pub fn focus_chain(&mut self, screen: usize, chain: &[NodeUid]) {
        let Some((inner, id)) = chain
            .iter()
            .enumerate()
            .find_map(|(index, &uid)| Some((&chain[..index], self.node_by_uid(uid)?)))
        else {
            return;
        };
        if screen >= self.screens.len() {
            return;
        }
        let active = self.active_screen;
        self.activate_screen(screen);
        if !self.contains(self.view_root, id) {
            self.view_root = self.root;
        }
        self.focus(id, true);
        self.wake_focused();
        if inner.is_empty() {
            self.selected(id);
        } else {
            self.send_event(
                id,
                StandardEvent::FocusChain {
                    screen,
                    chain: inner.to_vec(),
                },
            );
        }
        self.activate_screen(active);
    }

    /// Whether keys on the screen go into an applet, rather than to a selector
    pub fn screen_focus_inside(&self, screen: usize) -> bool {
        if screen == self.active_screen {
            return !self.is_traversing();
        }
        self.screens.get(screen).is_some_and(|shown| shown.focus.1)
    }

    pub const fn active_screen(&self) -> usize {
        self.active_screen
    }

    /// Adds or removes screens; new ones start with the active one's focus and view root
    pub fn set_screen_count(&mut self, count: usize) {
        let count = count.max(1);
        if self.active_screen >= count {
            self.activate_screen(count - 1);
        }
        let focused = self.focused_node();
        let focus = (focused, self.is_inner(focused));
        let view_root = self.view_root;
        self.screens.resize_with(count, || Screen {
            size: None,
            panes: Vec::new(),
            focus,
            view_root,
            zoom: Zoom::default(),
        });
        self.damaged = true;
    }

    /// Mirrors its holder's screens (`StandardEvent::ScreenViews`): their count, the active one and each size.
    /// The active one too: activating a screen just added leaves it unsized.
    pub fn set_screen_views(&mut self, sizes: Vec<Option<DisplayContainerSize>>, active: usize) {
        self.set_screen_count(sizes.len());
        self.activate_screen(active);
        for (index, size) in sizes.into_iter().enumerate() {
            self.resize_screen(index, size);
        }
    }

    /// The screen's size (`None`: not shown), `WindowResized` for the active one
    pub fn resize_screen(&mut self, screen: usize, size: Option<DisplayContainerSize>) {
        if screen == self.active_screen {
            if let Some(size) = size {
                self.handle_event(StandardEvent::UIEvent(UIEvent::WindowResized(size)));
            }
        } else if let Some(screen) = self.screens.get_mut(screen)
            && screen.size != size
        {
            screen.size = size;
            if size.is_none() {
                screen.panes.clear();
            }
            self.damaged = true;
        }
    }

    /// Keys and the treeview go to the screen from now on: focus goes back where it was left on it
    /// (inside an applet, where the applet's own focus is now)
    pub fn activate_screen(&mut self, screen: usize) {
        if screen == self.active_screen || screen >= self.screens.len() {
            return;
        }
        let focused = self.focused_node();
        let left = Screen {
            size: self.latest_size,
            panes: std::mem::take(&mut self.panes),
            focus: (focused, self.is_inner(focused)),
            view_root: self.view_root,
            zoom: std::mem::take(&mut self.zoom),
        };
        let Screen {
            size,
            panes,
            focus: (id, inner),
            view_root,
            zoom,
        } = std::mem::replace(&mut self.screens[screen], left);
        self.screens.swap(screen, self.active_screen);
        self.active_screen = screen;
        self.latest_size = size;
        self.panes = panes;
        self.pointer_grab = None;
        self.zoom = zoom;
        self.view_root = self.live_or_root(view_root);
        if self.contains(self.view_root, id) {
            // the zoom-out view's center stays
            let last_focus = self.zoom.last_focus;
            self.focus(id, inner && self.has_main(id));
            self.zoom.last_focus = last_focus;
            self.wake_focused();
        }
        self.damaged = true;
        // now, so the applets get the events that follow on the screen too (eg the click that activated it)
        self.send_screen_views();
    }

    pub fn screen_count(&self) -> usize {
        self.screens.len()
    }

    /// The node the screen's focus is on (as of the last `update_layout` for an inactive one)
    pub fn screen_focused_node(&self, screen: usize) -> NodeId {
        if screen == self.active_screen {
            return self.focused_node();
        }
        self.screens
            .get(screen)
            .map_or(self.root, |shown| self.live_or_root(shown.focus.0))
    }

    pub fn screen_size(&self, screen: usize) -> Option<DisplayContainerSize> {
        if screen == self.active_screen {
            return self.latest_size;
        }
        self.screens.get(screen)?.size
    }

    /// Whether a pane has the pointer until a button is released
    pub const fn has_pointer_grab(&self) -> bool {
        self.pointer_grab.is_some()
    }

    pub fn children(&self, id: NodeId) -> &[NodeId] {
        &self.nodes[id].children
    }

    /// New children of the node go inside its main (see `NodularAppletInitializer::holds_children`)
    pub fn holds_children(&self, id: NodeId) -> bool {
        self.nodes
            .get(id)
            .and_then(|node| node.main.as_ref())
            .is_some_and(|main| main.get_treeview().holds_children)
    }

    /// Its main frames what it shows on `screen` itself (see `StandardApplet::frames_itself`)
    fn frames_itself(&self, id: NodeId, screen: usize) -> bool {
        // a pane's node may have gone since the layout (`frames_panes`)
        let main = self.nodes.get(id).and_then(|node| node.main.as_ref());
        main.is_some_and(|main| {
            let treeview = main.get_treeview();
            treeview
                .screen_frames_itself
                .get(screen)
                .copied()
                .filter(|_| treeview.screen_windows)
                .unwrap_or(treeview.frames_itself)
        })
    }

    /// Whether its panes on `screen` (as of the last `update_layout`) have its gap around them: not a lone one filling
    /// it unframed (`always_frame` off) that doesn't frame itself either (#159)
    pub fn frames_panes(&self, screen: usize) -> bool {
        !matches!(self.screen_panes(screen), [pane] if !pane.framed && !self.frames_itself(pane.node, screen))
    }

    /// What is on `screen`, from the last `update_layout` (nothing if there is no such screen)
    fn screen_panes(&self, screen: usize) -> &[Pane] {
        if screen == self.active_screen {
            &self.panes
        } else {
            self.screens
                .get(screen)
                .map_or(&[], |shown| shown.panes.as_slice())
        }
    }

    /// Its applet's treeview label (or `EMPTY_LABEL`)
    pub fn label(&self, id: NodeId) -> String {
        self.applet_treeview(id).get_root_value().clone()
    }

    /// Its main's inner tree (or `EMPTY_LABEL`), marked `▾` if it has inner elements or children,
    /// or `▸` and hidden if collapsed (its children too, see `get_treeview_of`)
    fn applet_treeview(&self, id: NodeId) -> WorldTree<String> {
        let node = &self.nodes[id];
        let mut treeview = match &node.main {
            None => WorldTree::Base(EMPTY_LABEL.to_string()),
            Some(main) => {
                let published = main.get_treeview();
                let icon = node_icon(&published);
                let mut treeview = published.tree;
                if let Some(icon) = icon {
                    root_label_mut(&mut treeview).insert_str(0, &format!("{icon} "));
                }
                if node.hibernated.is_some() {
                    root_label_mut(&mut treeview).insert_str(0, INACTIVE_MARK);
                }
                treeview
            }
        };
        if node.collapsed {
            return WorldTree::Base(format!("▸ {}", treeview.get_root_value()));
        }
        if has_inner_elements(&treeview) || !node.children.is_empty() {
            root_label_mut(&mut treeview).insert_str(0, "▾ ");
        }
        treeview
    }

    /// Its applet's own label (`EMPTY_LABEL` without one), for commands
    pub fn applet_title(&self, id: NodeId) -> String {
        self.nodes[id].main.as_ref().map_or_else(
            || EMPTY_LABEL.to_string(),
            |main| main.get_treeview().tree.get_root_value().clone(),
        )
    }

    /// The registered spawner its applet is from, or `wl_surface`, `container` (no main) or `applet` (unsaved,
    /// eg the help), for commands
    pub fn applet_type(&self, id: NodeId) -> String {
        let node = &self.nodes[id];
        if self.wl_surface_of(id).is_some() {
            return "wl_surface".to_string();
        }
        let Some(main) = &node.main else {
            return "container".to_string();
        };
        let saved = node.hibernated.clone().or(main.get_treeview().saved);
        match saved {
            Some(SavedApplet::Spawner { name, .. }) => name,
            Some(SavedApplet::Wl(_)) => "wl_surface".to_string(),
            None => "applet".to_string(),
        }
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.nodes[id].parent
    }

    /// Its icon and label, without the treeview's marks (eg its title in the zoom-out view)
    fn title(&self, id: NodeId) -> String {
        let Some(main) = &self.nodes[id].main else {
            return EMPTY_LABEL.to_string();
        };
        let published = main.get_treeview();
        let label = published.tree.get_root_value();
        node_icon(&published).map_or_else(|| label.clone(), |icon| format!("{icon} {label}"))
    }

    /// Its icon drawn in place of its Nerd Font one, once loaded: its app's (`app_icon`), else its applet's own
    fn app_image(&self, id: NodeId) -> Option<Image> {
        let published = self.nodes[id].main.as_ref()?.get_treeview();
        match app_icon(published.saved.as_ref()) {
            Some(app_id) => icons::apps().get_app(app_id),
            None => (published.app_icons.iter())
                .find(|(path, _)| *path == WorldTreePath::root())
                .and_then(|(_, icon)| icons::apps().get_icon(icon)),
        }
    }

    /// Its title's color: a group's own (#76) or a link's project's (`Treeview::colors` at its root), else the
    /// palette's
    fn title_color(&self, id: NodeId) -> Color {
        self.nodes[id]
            .main
            .as_ref()
            .and_then(|main| {
                let published = main.get_treeview();
                group_color(published.saved.as_ref()).or_else(|| {
                    (published.colors.iter())
                        .find(|(path, _)| path.0.is_empty())
                        .map(|&(_, color)| color)
                })
            })
            .unwrap_or(settings::get().palette.fg)
    }

    /// It is a link to a stored project (#112): its zoom-out title is underlined, like its treeview row
    fn is_link(&self, id: NodeId) -> bool {
        (self.nodes[id].main.as_ref())
            .and_then(|main| {
                main.get_treeview()
                    .saved
                    .as_ref()
                    .and_then(project_link::target)
            })
            .is_some()
    }

    /// Starts the focused node's wl client if it is hibernating
    pub fn wake_focused(&mut self) {
        let id = self.focused_node();
        let Some(saved) = self.nodes[id].hibernated.take() else {
            return;
        };
        let (initializer, awaiting) = match saved {
            SavedApplet::Wl(wl) => session::wake(&wl),
            saved => (session::restore(saved), None),
        };
        self.replace_main(id, initializer, awaiting);
    }

    /// Starts the saved wl client in the node, in place of its main (eg a prompt to restore it)
    pub fn start_wl(&mut self, id: NodeId, wl: &SavedWl) {
        if !self.nodes.contains_key(id) {
            return;
        }
        let (initializer, awaiting) = session::start(wl);
        self.replace_main(id, initializer, awaiting);
    }

    /// Runs `initializer` in the node in place of its main
    pub fn replace_applet(&mut self, id: NodeId, initializer: NodularAppletInitializer) {
        if self.nodes.contains_key(id) {
            self.replace_main(id, initializer, None);
        }
    }

    fn replace_main(
        &mut self,
        id: NodeId,
        initializer: NodularAppletInitializer,
        awaiting: Option<AwaitedWl>,
    ) {
        self.set_main(id, initializer);
        let node = &mut self.nodes[id];
        node.awaiting = awaiting;
        // what it saved is replaced too
        node.hibernated = None;
        // before what's sent next (eg the focus that woke it), so that goes to the right screen
        self.send_screen_views();
    }

    /// Hides or shows the inner tree of the node's main in the treeview, if it has one
    pub fn toggle_collapsed(&mut self, id: NodeId) {
        let Some(node) = self.nodes.get(id) else {
            return;
        };
        let collapsible = node.collapsed
            || !node.children.is_empty()
            || node
                .main
                .as_ref()
                .is_some_and(|main| has_inner_elements(&main.get_treeview().tree));
        if collapsible {
            self.nodes[id].collapsed ^= true;
            self.damaged = true;
        }
    }

    /// Collapses or expands what `path` of the treeview points at: the node itself if the path ends at it,
    /// otherwise something inside its main, which is asked to do it
    pub fn toggle_collapsed_path(&mut self, path: &WorldTreePath) {
        let (node_path, inner) = path.split_world();
        let Some(id) = self.node_at(&node_path) else {
            return;
        };
        match inner {
            None => self.toggle_collapsed(id),
            Some(inner) => self.send_event(id, StandardEvent::ToggleCollapsed(inner)),
        }
    }

    /// Whether focus is inside the node's applet
    pub fn is_inner(&self, id: NodeId) -> bool {
        self.nodes
            .get(id)
            .is_some_and(|node| node.main.is_some() && matches!(node.focus, FocusIndex::Here))
    }

    /// Remembers the node, if its main saves, to restore it (`restore_closed`).
    /// Its ancestors end at this tree's root (the root completes them, `history::complete_ancestors`).
    fn record_closed(&self, id: NodeId) {
        let node = &self.nodes[id];
        let Some(mut saved) = node.main.as_ref().and_then(|main| {
            node.hibernated
                .clone()
                .or_else(|| main.get_treeview().saved)
        }) else {
            return;
        };
        // a closed link's project is saved to the store (and restored from there)
        project_link::flush(&mut saved);
        self.record(id, saved, Vec::new());
    }

    /// Remembers a group about to dissolve into `contents` (`unwrap`), to wrap them back in on restore
    fn record_dissolved(&self, id: NodeId, contents: &DetachedTree) {
        let node = &self.nodes[id];
        if node.parent.is_none() {
            return;
        }
        let Some(SavedApplet::Spawner {
            name,
            args,
            inner: Some(inner),
        }) = node
            .main
            .as_ref()
            .and_then(|main| main.get_treeview().saved)
        else {
            return;
        };
        if !GroupApplet::is_spawner(&name) {
            return;
        }
        let inner = SavedTree {
            id: inner.id,
            label: inner.label,
            icon: inner.icon,
            color: inner.color,
            directory: inner.directory,
            ..SavedTree::default()
        };
        let main = SavedApplet::Spawner {
            name,
            args,
            inner: Some(Box::new(inner)),
        };
        let uids = contents
            .children
            .iter()
            .filter_map(|child| child.uid)
            .collect();
        self.record(id, main, uids);
    }

    /// Records the node (not its children) as closed: its ancestors, previous sibling and children's uids
    fn record(&self, id: NodeId, main: SavedApplet, contents: Vec<NodeUid>) {
        let node = &self.nodes[id];
        let parent = node.parent.unwrap();
        let siblings = &self.nodes[parent].children;
        let index = self.child_index(parent, id);
        let ancestors =
            std::iter::successors(Some(parent), |&ancestor| self.nodes[ancestor].parent)
                .map(|ancestor| self.nodes[ancestor].uid)
                .collect();
        history::record(Closed {
            id: 0,
            tree: SavedTree {
                id: Some(node.uid),
                main: Some(main),
                half: node.half,
                ..SavedTree::default()
            },
            ancestors,
            prev: index
                .checked_sub(1)
                .map(|prev| self.nodes[siblings[prev]].uid),
            children: node
                .children
                .iter()
                .map(|&child| self.nodes[child].uid)
                .collect(),
            contents,
            group: None,
        });
    }

    /// Puts a closed node back under `parent` (hibernating, with its uid): after its previous sibling if that's
    /// still a child, else first if it was, else last. Its former children right after it become its children again.
    pub fn restore_closed(&mut self, parent: NodeId, entry: Closed) -> NodeId {
        let siblings = &self.nodes[parent].children;
        let index = match entry.prev {
            None => 0,
            Some(prev) => siblings
                .iter()
                .position(|&child| self.nodes[child].uid == prev)
                .map_or(siblings.len(), |position| position + 1),
        };
        let id = if entry.contents.is_empty() {
            let id = self.restore_subtree(Some(parent), entry.tree);
            sonamu_script::emit("open", vec![Value::Node(self.nodes[id].uid)]);
            id
        } else {
            self.rewrap_closed(parent, index, entry.tree, &entry.contents)
        };
        let run = self.nodes[parent].children[index..]
            .iter()
            .take_while(|&&child| entry.children.contains(&self.nodes[child].uid))
            .count();
        let parent_node = &mut self.nodes[parent];
        let adopted: Vec<NodeId> = parent_node.children[index..index + run].to_vec();
        parent_node.children.splice(index..index + run, [id]);
        let mut own_focus = FocusIndex::Here;
        parent_node.focus = match parent_node.focus {
            FocusIndex::Child(focused) if focused >= index + run => {
                FocusIndex::Child(focused + 1 - run)
            }
            FocusIndex::Child(focused) if focused >= index => {
                own_focus = FocusIndex::Child(focused - index);
                FocusIndex::Child(index)
            }
            focus => focus,
        };
        for &child in &adopted {
            self.nodes[child].parent = Some(id);
        }
        self.nodes[id].children = adopted;
        self.nodes[id].focus = own_focus;
        self.damaged = true;
        id
    }

    /// Makes the dissolved group again (live, with its uid) around the run of `parent`'s children from `index`
    /// that are its `contents`, which leave `parent` (not added to its children)
    fn rewrap_closed(
        &mut self,
        parent: NodeId,
        index: usize,
        tree: SavedTree,
        contents: &[NodeUid],
    ) -> NodeId {
        let Some(SavedApplet::Spawner {
            inner: Some(inner), ..
        }) = &tree.main
        else {
            return self.restore_subtree(Some(parent), tree);
        };
        let inner = (**inner).clone();
        let run = self.nodes[parent].children[index..]
            .iter()
            .take_while(|&&child| contents.contains(&self.nodes[child].uid))
            .count();
        let taken: Vec<NodeId> = self.nodes[parent]
            .children
            .drain(index..index + run)
            .collect();
        let had_view_root = taken
            .iter()
            .any(|&child| self.contains(child, self.view_root));
        let parent_node = &mut self.nodes[parent];
        // the restored node is focused next
        parent_node.focus = match parent_node.focus {
            FocusIndex::Child(focused) if focused >= index + run => {
                FocusIndex::Child(focused - run)
            }
            FocusIndex::Child(focused) if focused >= index => FocusIndex::Here,
            focus => focus,
        };
        let children = taken
            .into_iter()
            .map(|child| self.detach_subtree(child))
            .collect();
        let contents = DetachedTree {
            uid: inner.id,
            children,
            ..DetachedTree::default()
        };
        let id = self.insert_node_with_uid(
            Some(parent),
            tree.id,
            GroupApplet::rewrapper(contents, inner),
        );
        self.nodes[id].half = tree.half;
        if had_view_root {
            self.view_root = id;
        }
        id
    }

    /// Closes the node; its parent adopts its children in its place.
    /// If the focused child closed, the parent becomes focused.
    ///
    /// Returns whether something closed.
    pub fn close(&mut self, id: NodeId) -> bool {
        let Some(node) = self.nodes.get(id) else {
            return false;
        };
        let Some(parent_id) = node.parent else {
            log::warn!("Tried to close root");
            return false;
        };

        if self.view_root == id {
            self.view_root = parent_id;
        }
        self.record_closed(id);
        let index = self.child_index(parent_id, id);
        let closed = self.nodes.remove(id).unwrap();
        unregister(closed.uid);
        sonamu_script::emit("close", vec![Value::Node(closed.uid)]);
        for &orphan in &closed.children {
            self.nodes[orphan].parent = Some(parent_id);
        }
        if self.splice_child(parent_id, index, &closed.children) {
            self.selected(parent_id);
        }

        self.wl_surfaces.retain(|_, node_id| *node_id != id);
        self.damaged = true;
        true
    }

    /// Follows focused children down to the node that is focusing or focused on its main
    pub fn focused_node(&self) -> NodeId {
        let mut id = self.root;
        while let FocusIndex::Child(child_index) = self.nodes[id].focus {
            id = self.nodes[id].children[child_index];
        }
        id
    }

    pub fn focused_wl_surface(&self) -> Option<WlSurfaceId> {
        let id = self.focused_node();
        self.wl_surface_of(id).or(self.nodes[id].inner_wl_focus)
    }

    pub fn handle_event(&mut self, event: StandardEvent) {
        match event {
            // shown panes get their sizes in `update_layout`
            StandardEvent::UIEvent(UIEvent::WindowResized(size)) => {
                self.latest_size = Some(size);
                self.damaged = true;
                return;
            }
            StandardEvent::UIEvent(UIEvent::Mouse(mouse_event)) => {
                self.handle_mouse(mouse_event);
                return;
            }
            StandardEvent::UIEvent(UIEvent::Pinch(phase)) if self.zoomed_out() => {
                self.zoom_pinch(phase);
                return;
            }
            _ => {}
        }

        let id = self.focused_node();
        if let Some(main) = &self.nodes[id].main {
            main.send_event(event);
            return;
        }

        // a node without a main (eg a container) is focused itself, so this is the treeview selector
        let StandardEvent::UIEvent(ui_event) = event else {
            return;
        };
        if let Some(request) = standard_keybind_request(&ui_event) {
            // on the node itself, eg Super+P wraps it
            self.keybind_request = Some((id, request));
            return;
        }
        // releases, and modifiers on their own, stay in the selector
        let UIEvent::Key {
            symbol: Some(key),
            modifiers,
            pressed: true,
            ..
        } = ui_event
        else {
            return;
        };
        // traversal keys are the root's (`traversal`)
        if modifiers.shift && matches!(key, KeySymbol::Char('c' | 'C')) {
            self.reset_zoom_view();
        } else if modifiers.shift
            && let Some(shift) = match key {
                KeySymbol::ArrowKeyLeft => Some(-1),
                KeySymbol::ArrowKeyRight => Some(1),
                _ => None,
            }
        {
            self.swap_zoom_center(shift);
        } else if let Some(zoom_move) = match key {
            KeySymbol::ArrowKeyLeft => Some(Traversal::Sibling(-1)),
            KeySymbol::ArrowKeyRight => Some(Traversal::Sibling(1)),
            KeySymbol::ArrowKeyUp => Some(Traversal::Parent),
            KeySymbol::ArrowKeyDown => Some(Traversal::Child(0)),
            _ => None,
        } {
            self.move_zoom(zoom_move);
        } else if matches!(key, KeySymbol::Char(' ')) {
            self.toggle_collapsed(id);
        } else if matches!(key, KeySymbol::Enter)
            && let Some(center) = self.zoom_center(self.active_screen)
        {
            // into the zoom-out view's center
            self.focus(center, false);
        }
    }

    /// Whether a node without a main is focused at the end of the focus path (the treeview selector),
    /// rather than an applet. Asks the main if focus is in one (eg a group's own selector).
    pub fn is_traversing(&self) -> bool {
        self.nodes[self.focused_node()]
            .main
            .as_ref()
            .is_none_or(|main| main.get_treeview().traversing)
    }

    /// Sends the pane under the pointer (or the one holding the pointer grab) the event, relative to it.
    /// A press focuses the pane's applet.
    fn handle_mouse(&mut self, mut mouse_event: MouseEvent) {
        if self.zoomed_out() {
            if let Some(size) = self.latest_size
                && self.zoom_menu_mouse(size, &mouse_event)
            {
                return;
            }
            match mouse_event.kind {
                MouseEventKind::Scroll {
                    delta, stop, ctrl, ..
                } => {
                    if let Some(size) = self.latest_size {
                        self.zoom_scroll(size, delta, stop, ctrl);
                    }
                }
                MouseEventKind::Button {
                    button: ui::BTN_LEFT,
                    pressed,
                } => {
                    if let Some(size) = self.latest_size {
                        self.zoom_button(size, mouse_event.position, pressed);
                    }
                }
                MouseEventKind::Motion => self.zoom_motion(mouse_event.position),
                _ => {}
            }
            return;
        }
        let pane = match self.pointer_grab {
            Some(id) => self.panes.iter().find(|pane| pane.node == id),
            None => self
                .panes
                .iter()
                .find(|pane| pane.contains(mouse_event.position)),
        };
        let Some(&pane) = pane else {
            return;
        };

        if let MouseEventKind::Button { pressed, .. } = mouse_event.kind {
            self.pointer_grab = pressed.then_some(pane.node);
            // panes are from the last `update_layout`, so the node may have closed since
            if pressed
                && self
                    .nodes
                    .get(pane.node)
                    .is_some_and(|node| node.main.is_some())
            {
                self.focus(pane.node, true);
            }
        }
        mouse_event.position[0] -= f64::from(pane.rect[0]) + f64::from(pane.border);
        mouse_event.position[1] -= f64::from(pane.rect[1]) + f64::from(pane.border);
        self.send_event(
            pane.node,
            StandardEvent::UIEvent(UIEvent::Mouse(mouse_event)),
        );
    }

    /// A pointer event (not a press) on a screen, in its coords: to the pane under it, like `handle_mouse` but
    /// focusing nothing (#158). A main showing each screen a window (eg a group) is told the screen.
    pub fn screen_mouse(&mut self, screen: usize, mut mouse_event: MouseEvent) {
        if screen == self.active_screen {
            self.handle_mouse(mouse_event);
            return;
        }
        // its zoom-out view only acts on the active screen
        if self.zoom_shown_on(screen) {
            return;
        }
        let Some(&pane) = self
            .screen_panes(screen)
            .iter()
            .find(|pane| pane.contains(mouse_event.position))
        else {
            return;
        };
        mouse_event.position[0] -= f64::from(pane.rect[0]) + f64::from(pane.border);
        mouse_event.position[1] -= f64::from(pane.rect[1]) + f64::from(pane.border);
        let Some(main) = self
            .nodes
            .get(pane.node)
            .and_then(|node| node.main.as_ref())
        else {
            return;
        };
        main.send_event(if main.get_treeview().screen_windows {
            StandardEvent::ScreenMouse(screen, mouse_event)
        } else {
            StandardEvent::UIEvent(UIEvent::Mouse(mouse_event))
        });
    }

    /// The node `id` shows, following the children `focus` is under
    /// (eg another screen's focus, which the nodes' own focus doesn't point to)
    fn displayed_node_toward(&self, mut id: NodeId, focus: NodeId) -> NodeId {
        while let Some(child) = self.shown_child(id, focus) {
            id = child;
        }
        id
    }

    /// The child the node shows instead of itself, following the children `focus` is under
    fn shown_child(&self, id: NodeId, focus: NodeId) -> Option<NodeId> {
        let node = &self.nodes[id];
        if let Some(&child) = node
            .children
            .iter()
            .find(|&&child| self.contains(child, focus))
        {
            return Some(child);
        }
        match node.focus {
            // the focus is on this node itself (its own `focus` may point to another screen's)
            FocusIndex::Child(index) if id != focus => Some(node.children[index]),
            // a container has nothing of its own to show
            _ if node.main.is_none() => self.remembered_child(id),
            _ => None,
        }
    }

    /// Works out what is on screen, and resizes the shown applets to their panes.
    /// An applet on several screens gets the active one's pane, else the first one's.
    pub fn update_layout(&mut self) {
        self.update_zoom_anim();
        let mut shown = Vec::new();
        if let Some(size) = self.latest_size {
            let panes = self.layout(
                self.view_root,
                self.focused_node(),
                size,
                self.active_screen,
                true,
                Slide::NONE,
            );
            for pane in &panes {
                self.resize(pane.node, pane.inner_size());
            }
            if self
                .pointer_grab
                .is_some_and(|id| !panes.iter().any(|pane| pane.node == id))
            {
                self.pointer_grab = None;
            }
            shown.extend(panes.iter().map(|pane| pane.node));
            self.panes = panes;
            self.layout_swipe(size);
            // the swipe sized its ends' applets too; resizing them back for another screen each batch floods
            // wl clients with configures until they're dropped (closing their tabs)
            if let Some(swipe) = &self.swipe {
                shown.extend(swipe.panes.iter().flatten().map(|pane| pane.node));
            }
        }
        for index in 0..self.screens.len() {
            if index == self.active_screen {
                continue;
            }
            // its nodes may have gone meanwhile
            let screen = &self.screens[index];
            let view_root = self.live_or_root(screen.view_root);
            let focus = Some(screen.focus.0)
                .filter(|&id| self.contains(view_root, id))
                .unwrap_or(view_root);
            let Some(size) = screen.size else {
                continue;
            };
            let panes = self.layout(view_root, focus, size, index, false, Slide::NONE);
            for pane in &panes {
                if !shown.contains(&pane.node) {
                    self.resize(pane.node, pane.inner_size());
                    shown.push(pane.node);
                }
            }
            let screen = &mut self.screens[index];
            screen.view_root = view_root;
            if screen.focus.0 != focus {
                screen.focus = (focus, false);
            }
            screen.panes = panes;
        }
        self.send_screen_views();
    }

    /// Tells every main its size on each screen and the active screen, when that changed (#60).
    /// Not with a single screen, unless they were told of several before.
    fn send_screen_views(&mut self) {
        let count = self.screens.len();
        let mut sizes: HashMap<NodeId, Vec<Option<DisplayContainerSize>>> = HashMap::new();
        for index in 0..count {
            for pane in self.screen_panes(index) {
                sizes.entry(pane.node).or_insert_with(|| vec![None; count])[index] =
                    Some(pane.inner_size());
            }
        }
        let active = self.active_screen;
        for (id, node) in &mut self.nodes {
            let Some(main) = &node.main else {
                continue;
            };
            if count == 1 && node.screen_views.is_none() {
                continue;
            }
            let views = (
                sizes.remove(&id).unwrap_or_else(|| vec![None; count]),
                active,
            );
            if node.screen_views.as_ref() != Some(&views) {
                main.send_event(StandardEvent::ScreenViews {
                    sizes: views.0.clone(),
                    active,
                });
                node.screen_views = Some(views);
            }
        }
    }

    /// The panes showing `view_root` at `size`, with focus on `focus`
    /// (on `screen`); `remember` keeps how far the strips are scrolled
    fn layout(
        &self,
        view_root: NodeId,
        focus: NodeId,
        size: DisplayContainerSize,
        screen: usize,
        remember: bool,
        Slide { fixed, frame }: Slide,
    ) -> Vec<Pane> {
        let settings = settings::get();
        let (gap, border) = settings.gap_and_border_px();
        let framed = |px: u32| (px as f32 * frame).round().to_px();
        let (gap, border) = (framed(gap).cast_signed(), framed(border));
        let radius = settings.radius * frame;
        let full = [0, 0, size.width.cast_signed(), size.height.cast_signed()];
        let area = grow(full, -gap);
        let mut panes = Vec::new();
        let strips = Strips {
            focus,
            gap,
            remember,
            fixed,
            whole: false,
        };
        self.push_panes(view_root, area, full, &strips, &mut panes);
        for pane in &mut panes {
            pane.border = border;
            pane.radius = radius;
        }
        if let (false, [pane]) = (settings.always_frame, panes.as_mut_slice())
            && pane.rect == area
        {
            pane.rect = full;
            pane.clip = full;
            pane.border = 0;
            pane.radius = 0.0;
            pane.framed = false;
        }
        for pane in panes.iter_mut().filter(|pane| pane.framed) {
            if self.frames_itself(pane.node, screen) {
                // it frames its own content, with its own gap around it, so it takes this gap back
                pane.rect = grow(pane.rect, gap);
                pane.clip = grow(pane.clip, gap);
                pane.border = 0;
                pane.radius = 0.0;
                pane.framed = false;
            }
        }
        panes
    }

    /// The panes showing `id` in `rect`, cut to `clip`. A node's children are a strip (#144): side by side at their
    /// widths (half ones `Super+F`), scrolled as little as can be from where it was to show the one it shows whole.
    /// Only the last strip toward what it shows is on screen: a child showing one of its own takes the whole `rect`.
    fn push_panes(
        &self,
        mut id: NodeId,
        mut rect: [i32; 4],
        mut clip: [i32; 4],
        strips: &Strips,
        panes: &mut Vec<Pane>,
    ) {
        let Strips {
            focus,
            gap,
            remember,
            fixed,
            whole,
        } = *strips;
        while let Some(child) = self.shown_child(id, focus) {
            let fixed = fixed.filter(|&(strip, _)| strip == id);
            if fixed.is_none() && self.shown_child(child, focus).is_some() {
                id = child;
                continue;
            }
            let node = &self.nodes[id];
            let [x, y, width, height] = rect;
            let widths: Vec<i32> = node
                .children
                .iter()
                .map(|&child| {
                    if self.nodes[child].half {
                        (width - gap) / 2
                    } else {
                        width
                    }
                })
                .collect();
            let starts: Vec<i32> = widths
                .iter()
                .scan(0, |start, &width| {
                    let this = *start;
                    *start += width + gap;
                    Some(this)
                })
                .collect();
            let index = self.child_index(id, child);
            let end = starts
                .last()
                .zip(widths.last())
                .map_or(0, |(start, width)| start + width);
            let scroll = fixed.map_or_else(
                || {
                    let (scroll, laid_in) = node.scroll.get();
                    let scroll = if laid_in == 0 || laid_in == width + gap {
                        scroll
                    } else {
                        // resized: at the same children's edge as before (#191)
                        let scaled =
                            (scroll as f32 * (width + gap) as f32 / laid_in as f32).round() as i32;
                        starts
                            .iter()
                            .zip(&widths)
                            .flat_map(|(&start, &column)| [start, start + column - width])
                            .min_by_key(|edge| edge.abs_diff(scaled))
                            .unwrap_or(scaled)
                    };
                    scroll
                        .min(end - width)
                        .max(0)
                        .min(starts[index])
                        .max(starts[index] + widths[index] - width)
                },
                |(_, scroll)| scroll,
            );
            node.laid_scroll.set(scroll);
            if remember {
                node.scroll.set((scroll, width + gap));
            }
            if !whole {
                clip = intersect(clip, rect);
            }
            for (sibling, (&start, &column)) in node.children.iter().zip(starts.iter().zip(&widths))
            {
                let left = x + start - scroll;
                // scrolled to a fixed place, the shown child may be partly in sight too
                if (*sibling != child || fixed.is_some())
                    && (whole || (left < x + width && left + column > x))
                {
                    panes.push(Pane {
                        node: self.displayed_node_toward(*sibling, focus),
                        rect: [left, y, column, height],
                        clip,
                        border: 0,
                        radius: 0.0,
                        framed: true,
                    });
                }
            }
            if fixed.is_some() {
                return;
            }
            rect = [x + starts[index] - scroll, y, widths[index], height];
            id = child;
        }
        panes.push(Pane {
            node: id,
            rect,
            clip,
            border: 0,
            radius: 0.0,
            framed: true,
        });
    }

    /// Draws the swipe if both its ends are nodes of this world, else passes it into the node whose inner world
    /// has both (a node and its inner root are one), or stops it (`None`, or ends in different worlds)
    pub fn set_swipe(&mut self, view: Option<SwipeView>) {
        if view.is_none()
            && self.swipe.is_none()
            && self.zoom.preview.is_none()
            && self.swipe_sent_to.is_none()
        {
            return;
        }
        /// Where the swipe's `to` is: a node of this world, or (with `from`) inside `from`'s node
        enum To {
            Here(Option<NodeId>),
            Inside(Option<WorldTreePath>),
        }
        let mut draw = None;
        let mut pass = None;
        let zoom = view.as_ref().is_some_and(|view| view.zoom);
        if let Some(view) = view {
            let (from, from_inner) = view.from.split_world();
            let to = match view.to.as_ref().map(WorldTreePath::split_world) {
                // a zoom is drawn where its ends part, deeper ends shown by theirs
                Some((to, _)) if zoom && to != from => {
                    self.node_at(&to).map(|to| To::Here(Some(to)))
                }
                None if from_inner.is_none() => Some(To::Here(None)),
                None => Some(To::Inside(None)),
                Some((to, None)) if from_inner.is_none() => {
                    self.node_at(&to).map(|to| To::Here(Some(to)))
                }
                Some((to, to_inner)) if to == from => {
                    Some(To::Inside(Some(to_inner.unwrap_or_default())))
                }
                Some(_) => None,
            };
            match (self.node_at(&from), to) {
                (Some(from), Some(To::Here(to))) => {
                    draw = Some((from, to, view.vertical, view.progress))
                }
                (Some(node), Some(To::Inside(to))) => {
                    let view = SwipeView {
                        from: from_inner.unwrap_or_default(),
                        to,
                        ..view
                    };
                    pass = Some((node, view));
                }
                _ => {}
            }
        }
        let pass_to = pass.as_ref().map(|(node, _)| *node);
        if self.swipe_sent_to != pass_to
            && let Some(old) = self.swipe_sent_to.take()
        {
            self.send_event(old, StandardEvent::Swipe(None));
        }
        if let Some((node, view)) = pass {
            self.send_event(node, StandardEvent::Swipe(Some(view)));
            self.swipe_sent_to = Some(node);
        }
        self.zoom.preview = draw
            .filter(|_| zoom)
            .and_then(|(from, to, _, progress)| self.zoom_preview(from, to?, progress));
        self.swipe = draw
            .filter(|_| !zoom)
            .map(|(from, to, vertical, progress)| TreeSwipe {
                vertical,
                from,
                to,
                progress,
                panes: Default::default(),
                strip: None,
            });
        if let Some(size) = self.latest_size {
            self.layout_swipe(size);
        }
        self.damaged = true;
    }

    /// A zoom `progress` of the way from `from` to `to`, one holding the other without a main
    fn zoom_preview(&self, from: NodeId, to: NodeId, progress: f32) -> Option<ZoomPreview> {
        let holds = |outer, inner| {
            outer != inner && self.nodes[outer].main.is_none() && self.contains(outer, inner)
        };
        if holds(to, from) {
            Some(ZoomPreview {
                center: from,
                at: to,
                progress,
            })
        } else if holds(from, to) {
            Some(ZoomPreview {
                center: to,
                at: from,
                progress: 1.0 - progress,
            })
        } else {
            None
        }
    }

    /// What the swipe's ends show (each as if focused), resizing their applets
    fn layout_swipe(&mut self, size: DisplayContainerSize) {
        let Some(swipe) = &self.swipe else {
            return;
        };
        let ends = [Some(swipe.from), swipe.to];
        // siblings: the strip they are in
        // an end may have closed during the swipe
        let parent = self
            .nodes
            .get(swipe.from)
            .and_then(|node| node.parent)
            .filter(|&parent| {
                swipe
                    .to
                    .and_then(|to| self.nodes.get(to))
                    .is_some_and(|node| node.parent == Some(parent))
            });
        let mut scrolls = [0; 2];
        let panes = ends.map(|end| {
            end.filter(|&id| self.nodes.contains_key(id))
                .map_or_default(|id| {
                    let panes = self.layout(
                        self.view_root_for(id),
                        id,
                        size,
                        self.active_screen,
                        false,
                        Slide::NONE,
                    );
                    if let Some(parent) = parent {
                        let index = usize::from(Some(id) == swipe.to);
                        scrolls[index] = self.nodes[parent].laid_scroll.get();
                    }
                    panes
                })
        });
        for pane in panes.iter().flatten() {
            self.resize(pane.node, pane.inner_size());
        }
        if let Some(swipe) = &mut self.swipe {
            swipe.panes = panes;
            swipe.strip = parent.map(|parent| (parent, scrolls));
        }
    }

    /// The view root to lay out `id` focused: the view root if it holds it, else `id` itself
    fn view_root_for(&self, id: NodeId) -> NodeId {
        if self.contains(self.view_root, id) {
            self.view_root
        } else {
            id
        }
    }

    /// Every pane, bordered unless it is the only one; the focused one's border shows whether focus is inside it.
    /// Focus ending at a node without a main (eg the root) shows the zoom-out view instead (#145), but at the root
    /// with `at_root` (eg a group's overview), which shows that.
    pub fn get_window(&self, at_root: Option<&dyn Fn() -> UITree>) -> UITree {
        let overview = at_root.is_some() && self.focused_node() == self.root;
        if !overview
            && (self.zoomed_out() || self.zoom_progress(self.active_screen).is_some())
            && let Some(size) = self.latest_size
        {
            return self.zoom_window(self.active_screen, size);
        }
        self.get_window_with(at_root)
    }

    /// Whether an inactive screen shows its zoom-out view, not its panes
    fn zoom_shown_on(&self, screen: usize) -> bool {
        self.nodes[self.screen_focused_node(screen)].main.is_none()
            || self.zoom_progress(screen).is_some()
    }

    /// Whether the zoom-out view is shown, so panes don't take the pointer
    fn zoomed_out(&self) -> bool {
        self.swipe.is_none() && self.nodes[self.focused_node()].main.is_none()
    }

    /// Starts the zoom-out view springing when focus went to or from a node without a main, and ends it once there
    fn update_zoom_anim(&mut self) {
        let zoomed = self.nodes[self.focused_node()].main.is_none();
        let at_root = self.focused_node() == self.root;
        if let Some((was, was_at_root)) = self.zoom.was_zoomed
            && was != zoomed
        {
            self.zoom_menu = None;
            let center = if zoomed {
                self.zoom_center(self.active_screen)
            } else {
                Some(self.focused_node())
            };
            // 4 fingers already moved it
            self.zoom.anim = center
                .filter(|_| self.zoom.preview.is_none())
                .map(|center| ZoomAnim {
                    started: Instant::now(),
                    out: zoomed,
                    center,
                    at_root: if zoomed { at_root } else { was_at_root },
                });
        }
        self.zoom.was_zoomed = Some((zoomed, at_root));
        if self
            .zoom
            .anim
            .is_some_and(|anim| swipe::spring_progress(anim.started).is_none())
        {
            self.zoom.anim = None;
        }
        if self
            .zoom
            .pan
            .is_some_and(|(started, ..)| swipe::spring_progress(started).is_none())
        {
            self.zoom.pan = None;
        }
        if self
            .zoom
            .moves
            .as_ref()
            .is_some_and(|(started, _)| swipe::spring_progress(*started).is_none())
        {
            self.zoom.moves = None;
        }
        if self
            .zoom
            .rescale
            .is_some_and(|(started, _)| swipe::spring_progress(started).is_none())
        {
            self.zoom.rescale = None;
            if self.zoom.pinched.1.is_none() {
                self.bake_zoom_anchor();
                if let Some(size) = self.zoom.drawn.get() {
                    self.bound_zoom_free(size);
                }
            }
        }
        self.glide_zoom();
        self.zoom_edge_scroll();
    }

    /// While a drag is at the zoom-out view's edges: how fast it scrolls there (px of `size` a second; toward
    /// left and up is positive)
    fn zoom_edge_speed(&self) -> Option<[f32; 2]> {
        // px from the edge where it starts, and its speed at the edge
        const MARGIN: f64 = 48.0;
        const SPEED: f64 = 600.0;
        let press = self
            .zoom_press
            .filter(|press| ui::dragged(press.from, press.at))?;
        let size = [press.size.width, press.size.height].map(f64::from);
        let depth = |distance: f64| (1.0 - distance / MARGIN).clamp(0.0, 1.0);
        let depths = [0, 1].map(|axis| depth(press.at[axis]) - depth(size[axis] - press.at[axis]));
        depths
            .iter()
            .any(|&depth| depth != 0.0)
            .then(|| depths.map(|depth| (depth * SPEED) as f32))
    }

    /// Scrolls the zoom-out view while a drag is at its edges
    fn zoom_edge_scroll(&mut self) {
        let speed = self.zoom_edge_speed();
        let scale = self
            .zoom_press
            .and_then(|press| self.zoom_full_scale(self.active_screen, press.size));
        let Some(press) = &mut self.zoom_press else {
            return;
        };
        let now = Instant::now();
        let elapsed = now.duration_since(press.tick).as_secs_f32().min(0.1);
        press.tick = now;
        if let (Some(scale), Some(speed)) = (scale, speed) {
            for (scroll, speed) in press.scroll.iter_mut().zip(speed) {
                *scroll += speed * elapsed / scale;
            }
            self.damaged = true;
        }
    }

    /// A pinch in the zoom-out view scales it: apart, the views get bigger
    pub fn zoom_pinch(&mut self, phase: PinchPhase) {
        // from where a spring is
        if matches!(phase, PinchPhase::Begin { .. }) {
            self.zoom.pinched.0 = self.zoom_pinch_now(self.active_screen);
            self.zoom.rescale = None;
            // around the fingers (the pointer)
            self.anchor_zoom();
        }
        let (pinched, began) = &mut self.zoom.pinched;
        match phase {
            PinchPhase::Begin { .. } => *began = Some(*pinched),
            PinchPhase::Update { scale, .. } => {
                if let Some(began) = began
                    && scale > 0.0
                    && scale.is_finite()
                {
                    *pinched =
                        (*began * scale as f32).clamp(Self::ZOOM_PINCH[0], Self::ZOOM_PINCH[1]);
                }
            }
            PinchPhase::End { cancelled } => {
                if let Some(began) = began.take()
                    && cancelled
                {
                    *pinched = began;
                }
                self.bake_zoom_anchor();
                if let Some(size) = self.zoom.drawn.get() {
                    self.bound_zoom_free(size);
                }
            }
        }
        self.damaged = true;
    }

    /// How far a pinch may scale the zoom-out view
    const ZOOM_PINCH: [f32; 2] = [0.25, 4.0];

    /// The pinch scale, partway while it springs
    fn zoom_pinch_now(&self, screen: usize) -> f32 {
        let target = self.zoom_of(screen).pinched.0;
        self.zoom_of(screen)
            .rescale
            .map_or(target, |(started, from)| {
                from + (target - from) * swipe::spring_progress(started).unwrap_or(1.0)
            })
    }

    /// Springs the pinch scale to `target`
    fn rescale_zoom(&mut self, target: f32) {
        let from = self.zoom_pinch_now(self.active_screen);
        self.zoom.pinched.0 = target.clamp(Self::ZOOM_PINCH[0], Self::ZOOM_PINCH[1]);
        self.zoom.rescale = Some((Instant::now(), from));
        self.damaged = true;
    }

    /// Back to the zoom-out view's original scale and, if free, its center in the middle (Shift+C)
    fn reset_zoom_view(&mut self) {
        self.center_zoom_free();
        self.rescale_zoom(1.0);
    }

    /// Slides the free zoom-out view's center back to the middle, keeping its scale
    fn center_zoom_free(&mut self) {
        self.bake_zoom_anchor();
        self.zoom.glide = None;
        if Self::zoom_free_view() {
            let (carried, carried_rows, lateral) = self.zoom_pan_offset(self.active_screen);
            let (free, free_rows) = std::mem::replace(&mut self.zoom.free, ([0.0; 2], 0.0));
            let offset = [0, 1].map(|axis| carried[axis] + free[axis]);
            self.zoom.pan = Some((Instant::now(), offset, carried_rows + free_rows, lateral));
            self.damaged = true;
        }
    }

    /// Whether the zoom-out view is springing (zooming, panning or moving panes), so holders redraw
    pub fn zoom_animating(&self) -> bool {
        self.zoom.rescale.is_some()
            || self.zoom.glide.is_some()
            || self.zoom.fling.is_some()
            || self.zoom.anim.is_some()
            || self.zoom.pan.is_some()
            || self.zoom.moves.is_some()
            || self.zoom_edge_speed().is_some()
    }

    /// How far off its center the zoom-out view still is while panning to it (like `zoom_pan`)
    fn zoom_pan_offset(&self, screen: usize) -> ([f32; 2], f32, f32) {
        self.zoom_of(screen)
            .pan
            .map_or(([0.0; 2], 0.0, 0.0), |(started, offset, rows, lateral)| {
                let left = 1.0 - swipe::spring_progress(started).unwrap_or(1.0);
                (
                    offset.map(|value| value * left),
                    rows * left,
                    lateral * left,
                )
            })
    }

    /// The screen's zoom-out view (the active one's if there is no such screen)
    fn zoom_of(&self, screen: usize) -> &Zoom {
        match self.screens.get(screen) {
            Some(shown) if screen != self.active_screen => &shown.zoom,
            _ => &self.zoom,
        }
    }

    /// While the zoom-out view springs: how zoomed out it is, 0 (its center's view) to 1; holders redraw meanwhile
    pub fn zoom_progress(&self, screen: usize) -> Option<f32> {
        let zoom = self.zoom_of(screen);
        if let Some(preview) = zoom.preview {
            return Some(preview.progress);
        }
        let anim = zoom.anim?;
        let progress = swipe::spring_progress(anim.started).unwrap_or(1.0);
        Some(if anim.out { progress } else { 1.0 - progress })
    }

    /// Whether the screen's zoom-out view springs from or to the tree's root (a group's overview)
    pub fn zoom_springs_at_root(&self, screen: usize) -> bool {
        self.zoom_of(screen).anim.is_some_and(|anim| anim.at_root)
    }

    /// Whether 4 fingers move the screen's zoom-out view at the tree's root (a group's overview)
    pub fn zoom_previews_root(&self, screen: usize) -> bool {
        (self.zoom_of(screen).preview).is_some_and(|preview| preview.at == self.root)
    }

    /// The child focus was last under, else (it left, or focus never was under one) the first
    fn remembered_child(&self, id: NodeId) -> Option<NodeId> {
        let node = &self.nodes[id];
        node.last_child
            .filter(|child| node.children.contains(child))
            .or_else(|| node.children.first().copied())
    }

    /// The zoom-out view's center: where focus last was below the focused node, else its remembered child
    fn zoom_center(&self, screen: usize) -> Option<NodeId> {
        let focused = self.screen_focused_node(screen);
        let last_focus = self.zoom_of(screen).last_focus;
        if self.nodes.contains_key(last_focus)
            && last_focus != focused
            && self.contains(focused, last_focus)
        {
            return Some(last_focus);
        }
        self.remembered_child(focused)
    }

    /// Moves the zoom-out view's center like 3 fingers (siblings, parent, remembered child), staying below the
    /// focused node; focus stays
    pub fn move_zoom(&mut self, traversal: Traversal) {
        let focused = self.focused_node();
        let Some(center) = self.zoom_center(self.active_screen) else {
            return;
        };
        let target = match traversal {
            Traversal::Sibling(shift) => self.nodes[center].parent.and_then(|parent| {
                let index = self.child_index(parent, center).checked_add_signed(shift)?;
                self.nodes[parent].children.get(index).copied()
            }),
            Traversal::Parent => self.nodes[center]
                .parent
                .filter(|&parent| parent != focused),
            Traversal::Child(_) => self.remembered_child(center),
            _ => None,
        };
        if let Some(target) = target {
            self.set_zoom_center(target);
            self.center_zoom_free();
        }
    }

    /// Springs the free zoom-out view drawn at `size` back to where its middle is over its panes, so it can't float away
    fn bound_zoom_free(&mut self, size: DisplayContainerSize) {
        let back = self.zoom_overshoot(size);
        if back.iter().all(|value| value.abs() < f32::EPSILON) {
            return;
        }
        let (carried, carried_rows, lateral) = self.zoom_pan_offset(self.active_screen);
        for axis in [0, 1] {
            self.zoom.free.0[axis] += back[axis];
        }
        let offset = [0, 1].map(|axis| carried[axis] - back[axis]);
        self.zoom.pan = Some((Instant::now(), offset, carried_rows, lateral));
        self.damaged = true;
    }

    /// How far the free zoom-out view drawn at `size` is to move back so its middle is over its panes (px before
    /// scaling)
    fn zoom_overshoot(&self, size: DisplayContainerSize) -> [f32; 2] {
        let Some(ZoomLayout { panes, scale, .. }) = self.zoom_layout(self.active_screen, size, 1.0)
        else {
            return [0.0; 2];
        };
        let Some(bounds) = panes.iter().map(|pane| pane.rect).reduce(|a, b| {
            let [left, top] = [0, 1].map(|axis| a[axis].min(b[axis]));
            let [right, bottom] =
                [0, 1].map(|axis| (a[axis] + a[axis + 2]).max(b[axis] + b[axis + 2]));
            [left, top, right - left, bottom - top]
        }) else {
            return [0.0; 2];
        };
        let middle = [size.width, size.height].map(|length| length as f32 / scale / 2.0);
        [0, 1].map(|axis| {
            let [low, length] = [bounds[axis], bounds[axis + 2]].map(|value| value as f32);
            middle[axis] - middle[axis].clamp(low, low + length)
        })
    }

    /// Moves the free zoom-out view while 2 fingers scroll it, `delta` px of the view: harder past its bounds, and
    /// gliding on once they lift (`stop`)
    fn scroll_zoom_free(&mut self, size: DisplayContainerSize, delta: [f64; 2], stop: [bool; 2]) {
        // past its bounds, it moves this much of the scroll
        const RUBBER: f32 = 0.3;
        // slower, it doesn't glide (px before scaling a second)
        const GLIDE: f32 = 100.0;
        let Some(scale) = self.zoom_full_scale(self.active_screen, size) else {
            return;
        };
        self.zoom.glide = None;
        let back = self.zoom_overshoot(size);
        let moved = [0, 1].map(|axis| {
            let moved = -delta[axis] as f32 / scale;
            // further out
            if back[axis] * moved < 0.0 {
                moved * RUBBER
            } else {
                moved
            }
        });
        for axis in [0, 1] {
            self.zoom.free.0[axis] += moved[axis];
        }
        let now = Instant::now();
        let speed = match self.zoom.fling {
            Some((speed, last)) => {
                let elapsed = now.duration_since(last).as_secs_f32();
                if elapsed > 0.1 {
                    [0.0; 2]
                } else if elapsed > 0.001 {
                    [0, 1].map(|axis| 0.6 * speed[axis] + 0.4 * moved[axis] / elapsed)
                } else {
                    speed
                }
            }
            None => [0.0; 2],
        };
        self.zoom.fling = Some((speed, now));
        if stop.contains(&true) {
            self.zoom.fling = None;
            if speed[0].hypot(speed[1]) > GLIDE {
                self.zoom.glide = Some((speed, now));
            } else {
                self.bound_zoom_free(size);
            }
        }
        self.damaged = true;
    }

    /// Glides the free zoom-out view on, slowing (fast past its bounds), then springs it back into them; or springs
    /// it back once a scroll (eg a wheel's, which has no end) rests
    fn glide_zoom(&mut self) {
        // how fast it slows, a second; past its bounds
        const FRICTION: f32 = 4.0;
        const BRAKE: f32 = 25.0;
        const STOPPED: f32 = 20.0;
        let Some(size) = self.zoom.drawn.get() else {
            return;
        };
        if let Some((_, last)) = self.zoom.fling
            && last.elapsed().as_secs_f32() > 0.15
        {
            self.zoom.fling = None;
            if self.zoom_press.is_none() {
                self.bound_zoom_free(size);
            }
        }
        let Some((speed, last)) = self.zoom.glide else {
            return;
        };
        let now = Instant::now();
        let elapsed = now.duration_since(last).as_secs_f32().min(0.05);
        for axis in [0, 1] {
            self.zoom.free.0[axis] += speed[axis] * elapsed;
        }
        let back = self.zoom_overshoot(size);
        let speed = [0, 1].map(|axis| {
            let friction = if back[axis].abs() > f32::EPSILON {
                BRAKE
            } else {
                FRICTION
            };
            speed[axis] * (-friction * elapsed).exp()
        });
        self.damaged = true;
        if speed[0].hypot(speed[1]) < STOPPED {
            self.zoom.glide = None;
            self.bound_zoom_free(size);
        } else {
            self.zoom.glide = Some((speed, now));
        }
    }

    /// Starts scaling the free zoom-out view around the pointer (baking in an earlier one)
    fn anchor_zoom(&mut self) {
        self.bake_zoom_anchor();
        if !Self::zoom_free_view() {
            return;
        }
        let (Some(size), Some(pointer)) = (self.zoom.drawn.get(), self.zoom.pointer) else {
            return;
        };
        let Some(scale) = self.zoom_full_scale(self.active_screen, size) else {
            return;
        };
        let middle = [size.width, size.height].map(|length| f64::from(length) / 2.0);
        let from_middle = [0, 1].map(|axis| (pointer[axis] - middle[axis]) as f32);
        self.zoom.anchor = Some((from_middle, scale));
    }

    /// How far scaling around the pointer moved the free view so far, at `scale` (px before scaling)
    fn zoom_anchor_shift(&self, screen: usize, scale: f32) -> [f32; 2] {
        self.zoom_of(screen)
            .anchor
            .map_or([0.0; 2], |(from_middle, began)| {
                from_middle.map(|value| value * (1.0 / scale - 1.0 / began))
            })
    }

    /// Ends scaling around the pointer, keeping where it moved the view
    fn bake_zoom_anchor(&mut self) {
        let Some(scale) = self
            .zoom
            .drawn
            .get()
            .and_then(|size| self.zoom_full_scale(self.active_screen, size))
        else {
            self.zoom.anchor = None;
            return;
        };
        let shift = self.zoom_anchor_shift(self.active_screen, scale);
        self.zoom.anchor = None;
        for axis in [0, 1] {
            self.zoom.free.0[axis] += shift[axis];
        }
    }

    /// Swaps the zoom-out view's center with a sibling; it stays the center
    fn swap_zoom_center(&mut self, shift: isize) {
        if let Some(center) = self.zoom_center(self.active_screen) {
            self.move_zoom_panes(|tree| {
                tree.swap_sibling(center, shift);
                tree.remember_zoom_center(center);
            });
        }
    }

    /// Makes the node (below the focused one) the zoom-out view's center; its ancestors remember it, so the rows
    /// below follow it
    fn set_zoom_center(&mut self, id: NodeId) {
        self.pan_zoom(|tree| tree.remember_zoom_center(id));
    }

    /// Like `set_zoom_center`, without panning
    fn remember_zoom_center(&mut self, id: NodeId) {
        let focused = self.focused_node();
        self.zoom.last_focus = id;
        let mut child = id;
        while child != focused
            && let Some(parent) = self.nodes[child].parent
        {
            self.nodes[parent].last_child = Some(child);
            child = parent;
        }
        self.damaged = true;
    }

    /// Changes the zoom-out view, panning from where the old center was, carrying on a pan underway. Lateral if
    /// the center stays among the same siblings.
    fn pan_zoom(&mut self, change: impl FnOnce(&mut Self)) {
        let old = self.zoom_center(self.active_screen);
        let before = old.and_then(|old| Some((self.nodes[old].parent, self.zoom_position(old)?)));
        let (carried, carried_rows, carried_lateral) = self.zoom_pan_offset(self.active_screen);
        change(self);
        if let (Some(old), Some((old_parent, (before, before_row)))) = (old, before)
            && let Some((after, after_row)) = self.zoom_position(old)
        {
            let moved = [0, 1].map(|axis| (before[axis] - after[axis]) as f32);
            let siblings = self
                .zoom_center(self.active_screen)
                .map(|center| self.nodes[center].parent)
                == Some(old_parent);
            // a lateral move slides only the center's row and those below, under its parent
            let (moved, lateral) = if siblings && before_row == after_row {
                ([0.0, moved[1]], carried_lateral + moved[0])
            } else {
                (moved, carried_lateral)
            };
            let mut offset = [0, 1].map(|axis| moved[axis] + carried[axis]);
            let mut rows = (before_row - after_row) as f32 + carried_rows;
            if Self::zoom_free_view() {
                // free: it stays put, but for the lateral part
                let (free, free_rows) = &mut self.zoom.free;
                for axis in [0, 1] {
                    free[axis] += offset[axis];
                }
                *free_rows += rows;
                (offset, rows) = ([0.0; 2], 0.0);
            }
            self.zoom.pan = Some((Instant::now(), offset, rows, lateral));
        }
    }

    /// Whether the zoom-out view floats freely (`ZoomOutView::Free`)
    fn zoom_free_view() -> bool {
        settings::get().zoom_out.view == ZoomOutView::Free
    }

    /// Changes the zoom-out view (eg moves a node), each pane sliding from where it was to its new place
    fn move_zoom_panes(&mut self, change: impl FnOnce(&mut Self)) {
        let before = self.zoom_occurrences();
        // a free view stays put
        self.pan_zoom(change);
        // `before` has them in
        self.zoom.pan = None;
        self.zoom.moves = None;
        let moves = self
            .zoom_occurrences()
            .into_iter()
            .filter_map(|(key, after)| {
                let before = before.get(&key)?;
                let offset = [0, 1].map(|axis| before[axis] - after[axis]);
                (offset != [0; 2]).then_some((key, offset.map(|value| value as f32)))
            })
            .collect();
        self.zoom.moves = Some((Instant::now(), moves));
        self.damaged = true;
    }

    /// Where each node's panes are in the zoom-out view (before scaling), by occurrence
    fn zoom_occurrences(&self) -> ZoomOccurrences<[i32; 2]> {
        let Some(ZoomLayout { panes, .. }) = self
            .latest_size
            .and_then(|size| self.zoom_layout(self.active_screen, size, 1.0))
        else {
            return HashMap::new();
        };
        let mut counts = HashMap::new();
        panes
            .iter()
            .map(|pane| {
                let count = counts.entry(pane.node).or_insert(0);
                *count += 1;
                ((pane.node, *count - 1), [pane.rect[0], pane.rect[1]])
            })
            .collect()
    }

    /// A scroll in the zoom-out view drawn at `size`: past a step, moves its center one node (sideways: siblings,
    /// down: child); a free one (`ZoomOutView::Free`) just moves. With Ctrl, it scales like a pinch (up: bigger).
    pub fn zoom_scroll(
        &mut self,
        size: DisplayContainerSize,
        [x, y]: [f64; 2],
        stop: [bool; 2],
        ctrl: bool,
    ) {
        const STEP: f64 = 50.0;
        // how much a px of scrolling scales it
        const RESCALE: f64 = 0.01;
        if ctrl {
            self.anchor_zoom();
            self.rescale_zoom(self.zoom.pinched.0 * (-y * RESCALE).exp() as f32);
            return;
        }
        if Self::zoom_free_view() {
            self.scroll_zoom_free(size, [x, y], stop);
            return;
        }
        let [moved_x, moved_y] = &mut self.zoom.scrolled;
        *moved_x += x;
        *moved_y += y;
        let [moved_x, moved_y] = self.zoom.scrolled;
        let zoom_move = if moved_x.abs() >= STEP {
            Some(Traversal::Sibling(if moved_x > 0.0 { 1 } else { -1 }))
        } else if moved_y.abs() >= STEP {
            Some(if moved_y > 0.0 {
                Traversal::Child(0)
            } else {
                Traversal::Parent
            })
        } else {
            None
        };
        if let Some(zoom_move) = zoom_move {
            self.move_zoom(zoom_move);
        }
        if zoom_move.is_some() || stop.contains(&true) {
            self.zoom.scrolled = [0.0; 2];
        }
    }

    /// Where 4 fingers down (Alt+Enter) go from the focus, as a path of this tree: the zoom-out view's center
    /// if focus is at a node without a main, else as far into the focused main as it says (its `zoom_focus`)
    pub fn zoom_target(&self) -> Option<WorldTreePath> {
        let world_path = |id| Some(WorldTreePath::from_tree_path(&self.path_of(id)?));
        let focused = self.focused_node();
        let Some(main) = &self.nodes[focused].main else {
            return world_path(self.zoom_center(self.active_screen)?);
        };
        // from the node itself: `zoom_focus` is from its main's inner root
        let mut path = world_path(focused)?;
        path.push_inner(&main.get_treeview().zoom_focus.clone()?);
        Some(path)
    }

    /// The zoom-out view's rows, each in its view's own place
    fn zoom_rows(&self, screen: usize) -> Option<ZoomRows> {
        let view = self.screen_size(screen)?;
        let (gap, border) = settings::get().gap_and_border_px();
        let gap = gap.cast_signed();
        let area = grow(
            [0, 0, view.width.cast_signed(), view.height.cast_signed()],
            -gap,
        );
        let unclipped = [i32::MIN / 2, i32::MIN / 2, i32::MAX, i32::MAX];
        // zooming in, on the node going in
        let zoom = self.zoom_of(screen);
        let center = match (zoom.preview, zoom.anim) {
            // following 4 fingers, from or to its center's view
            (Some(preview), _) if self.nodes.contains_key(preview.center) => preview.center,
            (_, Some(anim)) if !anim.out && self.nodes.contains_key(anim.center) => anim.center,
            _ => self
                .zoom_center(screen)
                .unwrap_or_else(|| self.screen_focused_node(screen)),
        };
        let mut chain = Vec::new();
        let mut id = center;
        let view_root = self.screen_view_root(screen);
        while id != view_root
            && let Some(parent) = self.nodes[id].parent
        {
            chain.push(id);
            id = parent;
        }
        chain.reverse();
        let mut id = center;
        while let Some(child) = self.remembered_child(id) {
            chain.push(child);
            id = child;
        }

        // a container shows the same row as the child it shows
        let mut rows: Vec<(NodeId, Vec<Pane>, bool)> = Vec::new();
        for id in chain {
            let strips = Strips {
                focus: id,
                gap,
                remember: false,
                fixed: None,
                whole: true,
            };
            let mut panes = Vec::new();
            self.push_panes(view_root, area, unclipped, &strips, &mut panes);
            for pane in &mut panes {
                pane.border = border;
            }
            let same = |(_, row, _): &(NodeId, Vec<Pane>, bool)| {
                row.iter()
                    .map(|pane| pane.node)
                    .eq(panes.iter().map(|pane| pane.node))
            };
            match rows.last_mut() {
                // a container's row is its child's
                Some(last) if same(last) => {
                    last.0 = id;
                    last.2 |= id == center;
                }
                _ => rows.push((id, panes, id == center)),
            }
        }
        Some(ZoomRows {
            center_row: rows.iter().position(|(_, _, center)| *center).unwrap_or(0),
            rows: rows
                .into_iter()
                .map(|(focus, panes, _)| (focus, panes))
                .collect(),
            center,
            step: view.height.cast_signed() + gap,
        })
    }

    /// Where the node's pane is in the zoom-out view: in its row's view (px, before scaling), and that row's offset from
    /// the center's. A pane shows the node it displays, eg a container's child.
    fn zoom_position(&self, id: NodeId) -> Option<([i32; 2], i32)> {
        let ZoomRows {
            rows, center_row, ..
        } = self.zoom_rows(self.active_screen)?;
        rows.iter().enumerate().find_map(|(index, (_, panes))| {
            let pane = panes.iter().find(|pane| self.contains(id, pane.node))?;
            Some((
                [pane.rect[0], pane.rect[1]],
                index as i32 - center_row as i32,
            ))
        })
    }

    /// Above the pane once zoomed out, unscaled: its node's title, its app's icon in place of the generic one
    fn zoom_title(&self, pane: &Pane, scale: f32) -> impl Iterator<Item = UITree> + use<> {
        // apart from their neighbours'
        const INSET: f32 = 4.0;
        let [x, y, width, _] = pane.rect.map(|value| value as f32 * scale);
        let top = y - f32::midpoint(ui::row_height(), font_size());
        let image = self.app_image(pane.node);
        let title = self.title(pane.node);
        let (title, left) = match image {
            Some(_) => (
                without_icon(&title).to_string(),
                ui::ICON_COLUMNS as f32 * ui::char_width(),
            ),
            None => (title, 0.0),
        };
        let title = Span::new(title, self.title_color(pane.node));
        let text = UITree::leaf_styled(
            ui::styled([if self.is_link(pane.node) {
                title.underlined()
            } else {
                title
            }]),
            Style::absolute(
                [x + INSET + left, top],
                [(width - 2.0 * INSET - left).max(0.0), font_size()],
            ),
        );
        image
            .filter(|_| width - 2.0 * INSET >= left)
            .map(|image| ui::icon(image, [x + INSET, top]))
            .into_iter()
            .chain([text])
    }

    /// The zoom-out view (#145) fitted in `size`: the swipe space drawn small. A row per node down the focused node's
    /// remembered chain (ancestors above), each the view focus there gives with all its strip's siblings, centered
    /// on that view; the focused node's remembered child is in the middle, a thin box around the views' column.
    pub fn zoom_window(&self, screen: usize, size: DisplayContainerSize) -> UITree {
        self.zoom_of(screen).drawn.set(Some(size));
        let active = screen == self.active_screen;
        let Some(ZoomLayout {
            panes,
            row_focus,
            center,
            scale,
            column,
        }) = self.zoom_layout(screen, size, self.zoom_progress(screen).unwrap_or(1.0))
        else {
            return UITree::leaf(UIElement::Nothing);
        };
        let settings = settings::get();
        let border = settings.border.unfocused;
        const DROP_LINE: f32 = 3.0;
        let titles = panes.iter().flat_map(|pane| self.zoom_title(pane, scale));
        // a drag's drop: a line on the side of the pane it goes to
        let drop_line = (self.zoom_drop(size))
            .filter(|_| active)
            .map(|(_, _, side, rect)| {
                let [x, y, width, height] = rect.map(|value| value as f32 * scale);
                let (position, size) = match side {
                    ZoomSide::Before => ([x - 1.0 - DROP_LINE, y], [DROP_LINE, height]),
                    ZoomSide::After => ([x + width + 1.0, y], [DROP_LINE, height]),
                    ZoomSide::Below => ([x, y + height + 1.0], [width, DROP_LINE]),
                };
                ui::rect(settings.palette.accent, position, size)
            });
        let marks = self.zoom_marks(screen, &panes, &row_focus, center, scale);
        let size_style = Style::absolute([0.0, 0.0], [size.width as f32, size.height as f32]);
        // a box: nothing is drawn outside `size`
        let scaled = UITree::new_styled(
            UIElement::Scaled(scale),
            size_style.clone(),
            vec![
                UITree::new_container_styled(
                    Style::absolute(
                        [0.0, 0.0],
                        [size.width as f32 / scale, size.height as f32 / scale],
                    ),
                    std::iter::once(self.window(&panes, None, screen))
                        .chain(self.zoom_previews(screen, &panes, &row_focus))
                        .collect(),
                ),
                ui::frame(
                    border,
                    0.0,
                    1.0 / scale,
                    Style::absolute(
                        [column[0] - 2.0 / scale, column[1] - 2.0 / scale],
                        [column[2] + 4.0 / scale, column[3] + 4.0 / scale],
                    ),
                    Vec::new(),
                ),
            ],
        );
        UITree::new_container_styled(
            size_style,
            std::iter::once(scaled)
                .chain(titles)
                .chain(drop_line)
                .chain(marks)
                .chain(
                    self.zoom_menu
                        .as_ref()
                        .filter(|_| active)
                        .map(|menu| menu.render([size.width as f32, size.height as f32])),
                )
                .collect(),
        )
    }

    /// Frames over the zoom-out view's panes (scaled by `scale`): the center's in the focused border's color, and while
    /// dragging, the node's in the accent, what is shown of its children greyed out (rows focused inside it)
    fn zoom_marks(
        &self,
        screen: usize,
        panes: &[Pane],
        row_focus: &[NodeId],
        center: NodeId,
        scale: f32,
    ) -> Vec<UITree> {
        const WIDTH: f32 = 3.0;
        let settings = settings::get();
        let settings = &*settings;
        let outline = |color, [x, y, width, height]: [f32; 4]| {
            ui::frame(
                color,
                settings.radius * scale,
                WIDTH,
                Style::absolute([x, y], [width, height]),
                Vec::new(),
            )
        };
        let scaled_rect = |pane: &Pane| pane.rect.map(|value| value as f32 * scale);
        let focus = panes
            .iter()
            .filter(|pane| pane.node == center)
            .map(|pane| outline(settings.border.focused, scaled_rect(pane)));
        let dragged = self
            .zoom_press
            .filter(|press| {
                screen == self.active_screen
                    && self.nodes.contains_key(press.node)
                    && ui::dragged(press.from, press.at)
            })
            .into_iter()
            .flat_map(|ZoomPress { node: id, .. }| {
                panes
                    .iter()
                    .zip(row_focus)
                    .filter(move |(pane, _)| self.contains(id, pane.node))
                    .map(move |(pane, &focus)| {
                        let [x, y, width, height] = scaled_rect(pane);
                        if focus != id && self.contains(id, focus) {
                            let mut grey = settings.palette.bg;
                            grey.0[3] = 0xB0;
                            ui::rect(grey, [x, y], [width, height])
                        } else {
                            outline(settings.palette.accent, [x, y, width, height])
                        }
                    })
            });
        focus.chain(dragged).collect()
    }

    /// Of a child preview, to a view
    const ZOOM_PREVIEW: f32 = 0.25;

    /// Room below each row of the zoom-out view for child previews (px, before scaling; none if they're off)
    fn zoom_preview_room(view_height: f32) -> f32 {
        let settings = settings::get();
        if !settings.zoom_out.child_previews {
            return 0.0;
        }
        settings.gap + view_height * Self::ZOOM_PREVIEW
    }

    /// The node beside its row's own (a sibling of the row's focus) whose place the pane is in, if it has
    /// children to preview
    fn zoom_previewed(&self, pane: &Pane, focus: NodeId) -> Option<NodeId> {
        if self.contains(focus, pane.node) || self.contains(pane.node, focus) {
            return None;
        }
        let mut slot = pane.node;
        while let Some(parent) = self.nodes[slot].parent
            && !self.contains(parent, focus)
        {
            slot = parent;
        }
        let parent = self.nodes[slot].parent?;
        (self.nodes[focus].parent == Some(parent) && !self.nodes[slot].children.is_empty())
            .then_some(slot)
    }

    /// Tiny views of the children of the nodes beside each row's own, under their panes (before scaling), as many as
    /// fit, at most 4
    fn zoom_previews(&self, screen: usize, panes: &[Pane], row_focus: &[NodeId]) -> Vec<UITree> {
        const LIMIT: usize = 4;
        let settings = settings::get();
        let settings = &*settings;
        let Some(view) = self
            .screen_size(screen)
            .filter(|_| settings.zoom_out.child_previews)
        else {
            return Vec::new();
        };
        let (gap, border) = settings.gap_and_border_px();
        let gap = gap as f32;
        let [width, height] = [view.width, view.height].map(|length| length as f32);
        let mini = [width, height].map(|length| length * Self::ZOOM_PREVIEW);
        panes
            .iter()
            .zip(row_focus)
            .filter_map(|(pane, &focus)| Some((pane, self.zoom_previewed(pane, focus)?)))
            .flat_map(|(pane, slot)| {
                let [x, y, pane_width, pane_height] = pane.rect.map(|value| value as f32);
                let fit = ((pane_width + gap) / (mini[0] + gap))
                    .floor()
                    .to_px()
                    .max(1) as usize;
                self.nodes[slot]
                    .children
                    .iter()
                    .take(fit.min(LIMIT))
                    .enumerate()
                    .map(move |(index, &child)| {
                        let shown = Pane {
                            node: self.displayed_node_toward(child, child),
                            rect: [0, 0, view.width.cast_signed(), view.height.cast_signed()],
                            clip: [0, 0, view.width.cast_signed(), view.height.cast_signed()],
                            border,
                            radius: settings.radius,
                            framed: true,
                        };
                        let position = [x + index as f32 * (mini[0] + gap), y + pane_height + gap];
                        UITree::new_styled(
                            UIElement::Scaled(Self::ZOOM_PREVIEW),
                            Style::absolute(position, mini),
                            vec![UITree::new_container_styled(
                                Style::absolute([0.0, 0.0], [width, height]),
                                vec![self.window(&[shown], None, screen)],
                            )],
                        )
                    })
            })
            .collect()
    }

    /// The zoom-out view's scale in `size`, fully zoomed out: 4 × 3 views fit, times a pinch
    fn zoom_full_scale(&self, screen: usize, size: DisplayContainerSize) -> Option<f32> {
        // pinched no further than a view filling `size`, or a quarter
        const LEAST: f32 = 0.25;
        let view = self.screen_size(screen)?;
        // across and down (the smaller scale of the two); the center view is in the middle, so an even count shows
        // halves at the edges
        let [across, down] = [4.0, 3.0];
        let [width, height] = [view.width, view.height].map(|length| length.max(1) as f32);
        let fit = (size.width as f32 / (across * width)).min(size.height as f32 / (down * height));
        let most = (size.width as f32 / width).min(size.height as f32 / height);
        let scale = (fit * self.zoom_pinch_now(screen).max(LEAST)).min(most);
        // drawn with no room (eg a small group's view): dividing by it would make NaN positions, drawn at the
        // top left, that no scroll moves
        (scale > 0.0 && scale.is_finite()).then_some(scale)
    }

    /// Where `zoom_window(size)` draws everything, before scaling, `zoomed` of the way (0 to 1) from the center's
    /// view filling `size` to all of it
    fn zoom_layout(
        &self,
        screen: usize,
        size: DisplayContainerSize,
        zoomed: f32,
    ) -> Option<ZoomLayout> {
        let view = self.screen_size(screen)?;
        let zoom = self.zoom_of(screen);
        let ZoomRows {
            rows,
            center,
            center_row,
            step,
        } = self.zoom_rows(screen)?;

        let [width, height] = [view.width, view.height].map(|length| length.max(1) as f32);
        let full_scale = self.zoom_full_scale(screen, size)?;
        let scale = 1.0 + (full_scale - 1.0) * zoomed;
        // rows have room for their titles above them, which aren't scaled, and for child previews below them
        let step = step as f32
            + ui::row_height() * zoomed / scale
            + Self::zoom_preview_room(height) * zoomed;
        // the center view's middle at the middle of `size`, from its top left; off by the pan left
        let (pan, pan_rows, lateral) = self.zoom_pan_offset(screen);
        let pan = [pan[0], pan[1] + pan_rows * step];
        // dragged at the edges, and floated (gone once zoomed in)
        let (free, free_rows) = zoom.free;
        let anchored = self.zoom_anchor_shift(screen, full_scale);
        let free = if Self::zoom_free_view() {
            [
                free[0] + anchored[0],
                free[1] + anchored[1] + free_rows * step,
            ]
            .map(|value| value * zoomed)
        } else {
            [0.0; 2]
        };
        let dragged = (self.zoom_press)
            .filter(|_| screen == self.active_screen)
            .map_or([0.0; 2], |press| press.scroll);
        let scroll = [0, 1].map(|axis| dragged[axis] + free[axis]);
        let [x_above, y] = [
            [size.width as f32, width, pan[0], scroll[0]],
            [size.height as f32, height, pan[1], scroll[1]],
        ]
        .map(|[size, length, pan, scroll]| {
            ((size / full_scale / 2.0 - length / 2.0) * full_scale * zoomed / scale + scroll + pan)
                .round() as i32
        });
        // a lateral pan leaves the rows above the center's and the box alone
        let x = x_above + lateral.round() as i32;
        // moved panes are still this far off
        let moves = zoom.moves.as_ref().map(|(started, moves)| {
            let left = 1.0 - swipe::spring_progress(*started).unwrap_or(1.0);
            (moves, left)
        });
        let mut counts = HashMap::new();
        let (panes, row_focus) = rows
            .iter()
            .enumerate()
            .flat_map(|(index, (focus, panes))| {
                let y = y + ((index as f32 - center_row as f32) * step).round() as i32;
                let x = if index < center_row { x_above } else { x };
                panes.iter().map(move |pane| (*focus, pane, [x, y]))
            })
            .map(|(focus, pane, [x, y])| {
                let count = counts.entry(pane.node).or_insert(0);
                *count += 1;
                let [moved_x, moved_y] = moves
                    .and_then(|(moves, left)| {
                        let offset = moves.get(&(pane.node, *count - 1))?;
                        Some(offset.map(|value| (value * left).round() as i32))
                    })
                    .unwrap_or_default();
                let rect = [
                    pane.rect[0] + x + moved_x,
                    pane.rect[1] + y + moved_y,
                    pane.rect[2],
                    pane.rect[3],
                ];
                let pane = Pane {
                    rect,
                    clip: rect,
                    ..*pane
                };
                (pane, focus)
            })
            .unzip();
        let top = y as f32 - center_row as f32 * step;
        let column_height = (rows.len() as f32 - 1.0) * step + height;
        Some(ZoomLayout {
            panes,
            row_focus,
            center,
            scale,
            column: [x_above as f32, top, width, column_height],
        })
    }

    /// The pane under `position` of the zoom-out view drawn at `size`, and `position` before scaling
    fn zoom_pane_at(
        &self,
        size: DisplayContainerSize,
        [x, y]: [f64; 2],
    ) -> Option<(Pane, [f64; 2])> {
        let ZoomLayout { panes, scale, .. } = self.zoom_layout(self.active_screen, size, 1.0)?;
        let scale = f64::from(scale);
        let at = [x / scale, y / scale];
        panes
            .into_iter()
            .find(|pane| pane.contains(at))
            .map(|pane| (pane, at))
    }

    /// During a drag in the zoom-out view drawn at `size`: the dragged node, the node whose pane it is over, which
    /// edge (left, right or bottom; the rest drops nothing), and that pane's rect (before scaling). Both stay
    /// below the focused node.
    fn zoom_drop(
        &self,
        size: DisplayContainerSize,
    ) -> Option<(NodeId, NodeId, ZoomSide, [i32; 4])> {
        // of the pane's width or height
        const EDGE: f64 = 0.25;
        let ZoomPress {
            node: id, from, at, ..
        } = self.zoom_press?;
        let focused = self.focused_node();
        if !self.nodes.contains_key(id)
            || !ui::dragged(from, at)
            || id == focused
            || !self.contains(focused, id)
        {
            return None;
        }
        let (pane, [x, y]) = self.zoom_pane_at(size, at)?;
        let target = pane.node;
        let [left, top, width, height] = pane.rect.map(f64::from);
        let [across, down] = [(x - left) / width, (y - top) / height];
        let (_, side) = [
            (across, ZoomSide::Before),
            (1.0 - across, ZoomSide::After),
            (1.0 - down, ZoomSide::Below),
        ]
        .into_iter()
        .filter(|(distance, _)| *distance < EDGE)
        .min_by(|a, b| a.0.total_cmp(&b.0))?;
        let parent = match side {
            ZoomSide::Below => target,
            _ => self.nodes[target].parent?,
        };
        (!self.contains(id, target)
            && self.contains(focused, parent)
            && !self.holds_children(parent))
        .then_some((id, target, side, pane.rect))
    }

    /// Takes `event` (at a position of the zoom-out view drawn at `size`) if it is for a pane's right-click menu: a right
    /// press on a pane opens it (the treeview's node actions); what is chosen is left for the holder (`take_zoom_action`)
    pub fn zoom_menu_mouse(&mut self, size: DisplayContainerSize, event: &MouseEvent) -> bool {
        if let MouseEventKind::Button {
            button: ui::BTN_RIGHT,
            pressed: true,
        } = event.kind
            && self.zoom_press.is_none()
            && let Some((pane, _)) = self.zoom_pane_at(size, event.position)
        {
            let closable = self.nodes[pane.node].parent.is_some();
            let position = event.position.map(|coord| coord as f32);
            self.zoom_menu = Some(Menu::new(pane.node, node_items(closable, false), position));
            self.damaged = true;
            return true;
        }
        let Some(menu) = &mut self.zoom_menu else {
            return false;
        };
        match menu.handle_mouse(event, [size.width as f32, size.height as f32]) {
            None => return false,
            Some(MenuEvent::Stay { damaged }) => self.damaged |= damaged,
            Some(MenuEvent::Close(item)) => {
                if let Some(MenuItem::Action(action)) = item {
                    self.zoom_action = Some((menu.target, action));
                }
                self.zoom_menu = None;
                self.damaged = true;
            }
        }
        true
    }

    /// The pointer moved in the zoom-out view; a drag there shows where it drops
    pub fn zoom_motion(&mut self, position: [f64; 2]) {
        self.zoom.pointer = Some(position);
        if let Some(press) = &mut self.zoom_press {
            press.at = position;
            self.damaged = true;
        }
    }

    /// A left press or release at `position` of the zoom-out view drawn at `size`. A click on the center focuses it
    /// (going in), on another node makes that the center. A drag to a pane's edge (`zoom_drop`) moves the node there, as
    /// the center. Anything else springs back from where dragging at the edges scrolled it (a free view stays).
    pub fn zoom_button(&mut self, size: DisplayContainerSize, position: [f64; 2], pressed: bool) {
        if pressed {
            self.zoom_press = self
                .zoom_pane_at(size, position)
                .map(|(pane, _)| ZoomPress {
                    node: pane.node,
                    from: position,
                    at: position,
                    size,
                    scroll: [0.0; 2],
                    tick: Instant::now(),
                });
            return;
        }
        self.zoom_motion(position);
        let drop = self.zoom_drop(size);
        let Some(ZoomPress {
            node: id,
            from,
            scroll,
            ..
        }) = self.zoom_press
        else {
            return;
        };
        if let Some((id, target, side, _)) = drop {
            // from where it scrolled to
            self.move_zoom_panes(|tree| {
                tree.zoom_press = None;
                // a free view keeps where it scrolled to
                if Self::zoom_free_view() {
                    for (free, scroll) in tree.zoom.free.0.iter_mut().zip(scroll) {
                        *free += scroll;
                    }
                }
                tree.move_node(id, target, side);
                tree.remember_zoom_center(id);
            });
            return;
        }
        self.zoom_press = None;
        if Self::zoom_free_view() {
            // floats where it scrolled to
            for (free, scroll) in self.zoom.free.0.iter_mut().zip(scroll) {
                *free += scroll;
            }
            self.bound_zoom_free(size);
        } else if scroll.iter().any(|value| value.abs() > f32::EPSILON) {
            let (carried, carried_rows, lateral) = self.zoom_pan_offset(self.active_screen);
            let offset = [0, 1].map(|axis| carried[axis] + scroll[axis]);
            self.zoom.pan = Some((Instant::now(), offset, carried_rows, lateral));
        }
        if self.nodes.contains_key(id) && !ui::dragged(from, position) {
            // a click
            if Some(id) == self.zoom_center(self.active_screen) {
                self.focus(id, false);
            } else {
                self.set_zoom_center(id);
            }
        }
    }

    /// The panes, `at_root` drawn while its root is focused. During a swipe, its ends slide past each other.
    fn get_window_with(&self, at_root: Option<&dyn Fn() -> UITree>) -> UITree {
        let focused = self.focused_node();
        let view = |id: NodeId, panes: &[Pane]| match at_root {
            Some(at_root) if id == self.root => at_root(),
            _ => self.window(panes, Some(focused), self.active_screen),
        };
        let (Some(swipe), Some(size)) = (&self.swipe, self.latest_size) else {
            return view(focused, &self.panes);
        };
        // an end (or their parent) closed during the swipe
        if [swipe.from]
            .into_iter()
            .chain(swipe.to)
            .chain(swipe.strip.map(|(strip, _)| strip))
            .any(|id| !self.nodes.contains_key(id))
        {
            return view(focused, &self.panes);
        }
        let [from_panes, to_panes] = &swipe.panes;
        // siblings scrolled differently: the strip slides from one's scroll to the other's (#144);
        // an unframed end (a lone pane) frames by the middle (#159)
        if let (Some((strip, [from_scroll, to_scroll])), Some(to)) = (swipe.strip, swipe.to)
            && from_scroll != to_scroll
        {
            let progress = swipe.progress;
            let framed =
                |panes: &[Pane]| f32::from(u8::from(!matches!(panes, [pane] if !pane.framed)));
            let frame = framed(from_panes)
                .max(2.0 * progress)
                .min(framed(to_panes).max(2.0 * (1.0 - progress)))
                .min(1.0);
            let layout = |id, fixed| {
                let slide = Slide { fixed, frame };
                self.layout(
                    self.view_root_for(id),
                    id,
                    size,
                    self.active_screen,
                    false,
                    slide,
                )
            };
            // at this frame, so it ends where each end is
            let [from_scroll, to_scroll] = [swipe.from, to].map(|id| {
                layout(id, None);
                self.nodes[strip].laid_scroll.get()
            });
            let scroll = from_scroll as f32 + (to_scroll - from_scroll) as f32 * progress;
            let panes = layout(swipe.from, Some((strip, scroll.round() as i32)));
            return self.window(&panes, Some(focused), self.active_screen);
        }
        // ends that show the same panes don't move, the focus ring does
        let nodes = |panes: &[Pane]| {
            let mut nodes: Vec<_> = panes.iter().map(|pane| pane.node).collect();
            nodes.sort_unstable();
            nodes
        };
        if let Some(to) = swipe.to
            && (at_root.is_none() || (swipe.from != self.root && to != self.root))
            && nodes(from_panes) == nodes(to_panes)
        {
            return self.ring_window(from_panes, swipe.from, to, swipe.progress);
        }
        swipe::slide(
            size,
            swipe.vertical,
            swipe.progress,
            view(swipe.from, from_panes),
            swipe.to.map(|to| view(to, to_panes)),
        )
    }

    /// `panes` without focus, and a focus ring partway from `from`'s pane to `to`'s
    fn ring_window(&self, panes: &[Pane], from: NodeId, to: NodeId, progress: f32) -> UITree {
        let rect = |id: NodeId| {
            let shown = self.displayed_node_toward(id, id);
            panes
                .iter()
                .find(|pane| pane.node == shown)
                .map(|pane| (pane.rect.map(|value| value as f32), pane))
        };
        let window = self.window(panes, None, self.active_screen);
        let Some((from_rect, pane)) = rect(from) else {
            return window;
        };
        let Some((to_rect, _)) = rect(to) else {
            return window;
        };
        let settings = settings::get();
        let color = if self.is_inner(self.focused_node()) {
            settings.border.focused
        } else {
            settings.palette.accent
        };
        let radius = pane.radius;
        // at least the usual width, so an unframed pane's focus still shows
        let border = (pane.border as f32).max(settings.border.width).max(2.0);
        UITree::new_container(vec![
            window,
            swipe::ring(from_rect, to_rect, progress, color, border, radius),
        ])
    }

    /// Paths whose children are all shown at once (`Treeview::shown_at_once`): its applets' own
    pub fn shown_at_once(&self) -> Vec<WorldTreePath> {
        let mut paths = Vec::new();
        for (id, node) in &self.nodes {
            let Some(path) = self.path_of(id) else {
                continue;
            };
            if let Some(main) = &node.main {
                paths.extend(
                    main.get_treeview()
                        .shown_at_once
                        .iter()
                        .map(|inner| WorldTreePath::join(&path, inner)),
                );
            }
        }
        paths
    }

    /// Paths whose treeview rows are in a color (`Treeview::colors`): groups' own, and its applets'
    pub fn treeview_colors(&self) -> Vec<(WorldTreePath, Color)> {
        let mut colors = Vec::new();
        for (id, node) in &self.nodes {
            let (Some(main), Some(path)) = (&node.main, self.path_of(id)) else {
                continue;
            };
            let published = main.get_treeview();
            if let Some(color) = group_color(published.saved.as_ref()) {
                colors.push((WorldTreePath::from_tree_path(&path), color));
            }
            colors.extend(
                published
                    .colors
                    .iter()
                    .map(|(inner, color)| (WorldTreePath::join(&path, inner), *color)),
            );
        }
        colors
    }

    /// Paths that are links to stored projects (`Treeview::links`): its own, and its applets'
    pub fn treeview_links(&self) -> Vec<WorldTreePath> {
        let mut links = Vec::new();
        for (id, node) in &self.nodes {
            let (Some(main), Some(path)) = (&node.main, self.path_of(id)) else {
                continue;
            };
            let published = main.get_treeview();
            if published
                .saved
                .as_ref()
                .and_then(project_link::target)
                .is_some()
            {
                links.push(WorldTreePath::from_tree_path(&path));
            }
            links.extend(
                published
                    .links
                    .iter()
                    .map(|inner| WorldTreePath::join(&path, inner)),
            );
        }
        links
    }

    /// Paths drawn with an icon of their own (`Treeview::app_icons`): its own wl clients', and its applets'
    pub fn treeview_app_icons(&self) -> Vec<(WorldTreePath, AppIcon)> {
        let mut icons = Vec::new();
        for (id, node) in &self.nodes {
            let (Some(main), Some(path)) = (&node.main, self.path_of(id)) else {
                continue;
            };
            let published = main.get_treeview();
            if let Some(app_id) = app_icon(published.saved.as_ref()) {
                icons.push((
                    WorldTreePath::from_tree_path(&path),
                    AppIcon::App(app_id.to_string()),
                ));
            }
            icons.extend(
                (published.app_icons.iter())
                    .map(|(inner, icon)| (WorldTreePath::join(&path, inner), icon.clone())),
            );
        }
        icons
    }

    /// Like `get_window`, for the screen (an inactive one shows no focus)
    pub fn get_screen_window(&self, screen: usize) -> UITree {
        if screen == self.active_screen {
            return self.get_window(None);
        }
        if self.zoom_shown_on(screen)
            && let Some(size) = self.screen_size(screen)
        {
            return self.zoom_window(screen, size);
        }
        self.window(self.screen_panes(screen), None, screen)
    }

    /// The panes on `screen`
    fn window(&self, panes: &[Pane], focused: Option<NodeId>, screen: usize) -> UITree {
        let settings = settings::get();
        // the history view has the keys: no pane shows focus
        let history_keys = sonamu_common::SIDE_VIEW_KEYS.load(Ordering::Relaxed);
        let panes = panes
            .iter()
            .filter(|pane| self.nodes.contains_key(pane.node))
            .map(|pane| {
                let node = &self.nodes[pane.node];
                let border = match node.focus {
                    _ if history_keys || Some(pane.node) != focused => settings.border.unfocused,
                    FocusIndex::Here if node.main.is_some() => settings.border.focused,
                    _ => settings.palette.accent,
                };
                let surface = node.main.as_ref().map_or_else(
                    || UITree::leaf(UIElement::Nothing),
                    |main| screen_surface(main, screen),
                );
                let frame = |[x, y]: [i32; 2]| {
                    let [x, y, width, height] =
                        [x, y, pane.rect[2], pane.rect[3]].map(|value| value as f32);
                    ui::frame(
                        border,
                        pane.radius,
                        pane.border as f32,
                        Style::absolute([x, y], [width, height]),
                        vec![surface],
                    )
                };
                if intersect(pane.rect, pane.clip) == pane.rect {
                    return frame([pane.rect[0], pane.rect[1]]);
                }
                // partly scrolled out of its strip: a box, so it isn't drawn outside it
                let [x, y, width, height] = pane.clip.map(|value| value as f32);
                UITree::new_container_styled(
                    Style::absolute([x, y], [width, height]),
                    vec![frame([
                        pane.rect[0] - pane.clip[0],
                        pane.rect[1] - pane.clip[1],
                    ])],
                )
            })
            .collect();
        UITree::new_container(panes)
    }

    /// The screen's view root's subtree; its root is at `view_root_path`
    pub fn get_view_treeview(&self, screen: usize) -> WorldTree<String> {
        WorldTree::World(Box::new(
            self.get_treeview_of(self.screen_view_root(screen)),
        ))
    }

    pub fn get_treeview(&self) -> WorldTree<String> {
        WorldTree::World(Box::new(self.get_treeview_of(self.root)))
    }

    /// The node's row (its main's treeview) over its children's, unless collapsed
    fn get_treeview_of(&self, id: NodeId) -> RecursiveTreeNode<WorldTree<String>> {
        let node = &self.nodes[id];
        let mut treeview = RecursiveTreeNode::from_value(self.applet_treeview(id));
        if !node.collapsed {
            for &child in &node.children {
                treeview.push_child_node(self.get_treeview_of(child));
            }
        }
        treeview
    }

    /// Down the focused children, then the focus inside the focused node's main
    pub fn get_focus_path(&self) -> WorldTreePath {
        let mut path = WorldTreePath::root();
        let mut id = self.root;
        while let FocusIndex::Child(index) = self.nodes[id].focus {
            path.0.push(Step::Child(index));
            id = self.nodes[id].children[index];
        }
        if let Some(main) = &self.nodes[id].main {
            path.push_inner(&main.get_treeview().focus);
        }
        path
    }
}

pub fn root_label_mut(treeview: &mut WorldTree<String>) -> &mut String {
    match treeview {
        WorldTree::Base(label) => label,
        WorldTree::World(node) => root_label_mut(node.get_value_mut()),
    }
}

/// Icons of wl clients whose app id contains one of the names
const WL_ICONS: [(&[&str], char); 4] = [
    (
        &[
            "foot",
            "alacritty",
            "kitty",
            "wezterm",
            "ghostty",
            "konsole",
            "term",
        ],
        '\u{f120}',
    ),
    (
        &[
            "firefox",
            "chrom",
            "qutebrowser",
            "brave",
            "librewolf",
            "zen",
        ],
        '\u{f0ac}',
    ),
    (&["dolphin", "nautilus", "thunar", "nemo"], '\u{f07b}'),
    (&["okular", "zathura", "evince"], '\u{f1c1}'),
];

/// A group's color (#76), by how it is saved
pub(crate) fn group_color(saved: Option<&SavedApplet>) -> Option<Color> {
    match saved? {
        SavedApplet::Spawner {
            inner: Some(contents),
            ..
        } => contents.color,
        _ => None,
    }
}

/// A group's icon until one is picked
pub(crate) const GROUP_ICON: char = '\u{f0b1}';

/// A Nerd Font icon for the applet, by how it is saved (`None`: no icon, eg the help).
/// A group's is the one it picked, if any.
pub(crate) fn icon(saved: Option<&SavedApplet>) -> Option<String> {
    let icon = match saved? {
        SavedApplet::Spawner {
            name,
            inner: Some(contents),
            ..
        } if GroupApplet::is_spawner(name) || name == project_link::SPAWNER => {
            return contents.icon.clone().or(Some(GROUP_ICON.to_string()));
        }
        // a link's project's, while it isn't loaded
        SavedApplet::Spawner { name, .. } if name == project_link::SPAWNER => {
            return project_link::icon(project_link::target(saved?)?)
                .or(Some(GROUP_ICON.to_string()));
        }
        SavedApplet::Spawner { name, .. } => match name.as_str() {
            "projects" => '\u{f0e8}',
            "command_hub" => '\u{f054}',
            "file_manager" => '\u{f07b}',
            "code_editor" => '\u{f121}',
            "image_viewer" => '\u{f03e}',
            "browser" => BROWSER_ICON,
            _ => GENERIC_ICON,
        },
        SavedApplet::Wl(wl) => wl_icon(wl.app_id.as_deref().unwrap_or_default()),
    };
    Some(icon.to_string())
}

/// Its applet's own icon (`Treeview::icon`), else its Nerd Font one from `saved`
fn node_icon(published: &Treeview) -> Option<String> {
    (published.icon.clone()).or_else(|| icon(published.saved.as_ref()))
}

/// A wl client's icon in `WL_ICONS`, else `GENERIC_ICON`
fn wl_icon(app_id: &str) -> char {
    let app_id = app_id.to_lowercase();
    WL_ICONS
        .iter()
        .find(|(names, _)| names.iter().any(|name| app_id.contains(name)))
        .map_or(GENERIC_ICON, |&(_, icon)| icon)
}

/// The icon of what has none of its own (a wl client's may be drawn with its app's, `app_icon`)
pub(crate) const GENERIC_ICON: char = '\u{f2d0}';

/// A browser page's, drawn with its favicon once it has one (#184)
const BROWSER_ICON: char = '\u{f268}';

/// The app id of a wl client with `GENERIC_ICON`, drawn with its app's icon once loaded (`Treeview::app_icons`)
fn app_icon(saved: Option<&SavedApplet>) -> Option<&str> {
    let SavedApplet::Wl(wl) = saved? else {
        return None;
    };
    let app_id = wl.app_id.as_deref().filter(|app_id| !app_id.is_empty())?;
    (wl_icon(app_id) == GENERIC_ICON).then_some(app_id)
}

/// `label` without its leading icon that an image may replace (`GENERIC_ICON`, `BROWSER_ICON`) and its space,
/// for the image in its place
pub(crate) fn without_icon(label: &str) -> &str {
    label
        .strip_prefix([GENERIC_ICON, BROWSER_ICON])
        .map_or(label, |rest| rest.strip_prefix(' ').unwrap_or(rest))
}

fn has_inner_elements(treeview: &WorldTree<String>) -> bool {
    matches!(treeview, WorldTree::World(node) if node.safe_get(&TreeNodePath(vec![0])).is_some())
}

/// What the client shows on `screen`: its window for it, if it has one per screen (`Treeview::screen_windows`)
fn screen_surface(main: &ClientHandle, screen: usize) -> UITree {
    let surface = main.get_surface();
    if !main.get_treeview().screen_windows {
        return surface;
    }
    surface
        .into_children()
        .into_iter()
        .nth(screen)
        .unwrap_or_else(|| UITree::leaf(UIElement::Nothing))
}

/// `rect` (`[x, y, width, height]`) with `by` more on every side
const fn grow([x, y, width, height]: [i32; 4], by: i32) -> [i32; 4] {
    [x - by, y - by, width + 2 * by, height + 2 * by]
}

/// Where two rects (`[x, y, width, height]`) overlap (empty if they don't)
fn intersect(a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
    let [left, top] = [a[0].max(b[0]), a[1].max(b[1])];
    let [right, bottom] = [
        (a[0] + a[2]).min(b[0] + b[2]),
        (a[1] + a[3]).min(b[1] + b[3]),
    ];
    [left, top, (right - left).max(0), (bottom - top).max(0)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nodular_applet::node_holder::client_spawners;
    use sonamu_common::sap::session::SavedApplet;
    use std::{
        collections::BTreeMap,
        sync::{Arc, RwLock},
    };

    #[test]
    fn only_wl_clients_with_the_generic_icon_get_their_apps() {
        let wl = |app_id: Option<&str>| {
            SavedApplet::Wl(SavedWl {
                argv: Vec::new(),
                cwd: None,
                app_id: app_id.map(str::to_string),
                title: String::new(),
                running: None,
            })
        };
        assert_eq!(
            app_icon(Some(&wl(Some("org.gimp.GIMP")))),
            Some("org.gimp.GIMP")
        );
        // its own glyph wins
        assert_eq!(app_icon(Some(&wl(Some("org.mozilla.firefox")))), None);
        assert_eq!(app_icon(Some(&wl(Some("")))), None);
        assert_eq!(app_icon(Some(&wl(None))), None);
        assert_eq!(app_icon(None), None);
        let label = format!("{GENERIC_ICON} GIMP");
        assert_eq!(without_icon(&label), "GIMP");
        assert_eq!(without_icon("GIMP"), "GIMP");
        // a page's favicon replaces its browser icon (#184)
        assert_eq!(without_icon(&format!("{BROWSER_ICON} Example")), "Example");
    }

    /// A node with a main (hibernating, so nothing runs)
    fn tab(children: Vec<SavedTree>) -> SavedTree {
        SavedTree {
            main: Some(SavedApplet::Spawner {
                name: "tab".to_string(),
                args: Vec::new(),
                inner: None,
            }),
            children,
            ..SavedTree::default()
        }
    }

    fn new_tree(saved: SavedTree) -> NodeTree {
        let event_loop = calloop::EventLoop::<()>::try_new().unwrap();
        let (spawn_client, attach_client) = client_spawners(
            &event_loop.handle(),
            Arc::new(RwLock::new(BTreeMap::new())),
            |(), _, _| {},
        );
        let (world, _calls) = calloop::channel::channel();
        NodeTree::restore(saved, spawn_client, attach_client, world)
    }

    /// A `tab` with a known uid
    fn tab_uid(uid: NodeUid, children: Vec<SavedTree>) -> SavedTree {
        SavedTree {
            id: Some(uid),
            ..tab(children)
        }
    }

    fn child_uids(tree: &NodeTree, id: NodeId) -> Vec<NodeUid> {
        tree.nodes[id]
            .children
            .iter()
            .map(|&child| tree.nodes[child].uid)
            .collect()
    }

    fn closed(uid: NodeUid, prev: Option<NodeUid>, children: Vec<NodeUid>) -> Closed {
        Closed {
            id: 0,
            tree: tab_uid(uid, Vec::new()),
            ancestors: Vec::new(),
            prev,
            children,
            contents: Vec::new(),
            group: None,
        }
    }

    /// Root with `tabs` as children (known uids); returns the tree and uids
    fn flat(count: usize) -> (NodeTree, Vec<NodeUid>) {
        let uids: Vec<NodeUid> = (0..count).map(|_| NodeUid::new()).collect();
        let saved = SavedTree {
            children: uids.iter().map(|&uid| tab_uid(uid, Vec::new())).collect(),
            ..SavedTree::default()
        };
        (new_tree(saved), uids)
    }

    fn node_with_uid(tree: &NodeTree, uid: NodeUid) -> NodeId {
        tree.nodes
            .iter()
            .find(|(_, node)| node.uid == uid)
            .unwrap()
            .0
    }

    /// The side view opening or closing keeps the same half width children in sight, whichever has focus (#191)
    #[test]
    fn resizing_keeps_the_strip_on_the_same_children() {
        let (wide, narrow) = (1601, 1200);
        for (before, after) in [(narrow, wide), (wide, narrow)] {
            // focus comes from either side, leaving the strip at that edge
            for (from, to) in [(3, 2), (2, 3), (4, 3), (1, 2)] {
                let (mut tree, uids) = flat(6);
                let ids: Vec<NodeId> = uids.iter().map(|&uid| node_with_uid(&tree, uid)).collect();
                for &id in &ids {
                    tree.toggle_half(id);
                }
                let shown = |tree: &mut NodeTree, width| {
                    tree.latest_size = Some(DisplayContainerSize::new(width, 1000));
                    tree.update_layout();
                    let mut shown: Vec<NodeId> = tree.panes.iter().map(|pane| pane.node).collect();
                    shown.sort_unstable();
                    shown
                };
                tree.focus(ids[from], false);
                shown(&mut tree, before);
                tree.focus(ids[to], false);
                let kept = shown(&mut tree, before);
                assert_eq!(kept.len(), 2);
                assert_eq!(
                    shown(&mut tree, after),
                    kept,
                    "{before} to {after}, {from} to {to}"
                );
                assert_eq!(
                    shown(&mut tree, before),
                    kept,
                    "back to {before}, {from} to {to}"
                );
            }
        }
    }

    /// A restored node goes right after its previous sibling, keeping its uid (#162)
    #[test]
    fn restore_closed_goes_after_prev() {
        let (mut tree, uids) = flat(3);
        let root = tree.root();
        let b = tree.nodes[root].children[1];
        assert!(tree.close(b));
        assert_eq!(child_uids(&tree, root), [uids[0], uids[2]]);
        let id = tree.restore_closed(root, closed(uids[1], Some(uids[0]), Vec::new()));
        assert_eq!(child_uids(&tree, root), uids);
        assert_eq!(tree.nodes[id].uid, uids[1]);
    }

    /// A first child stays first even if siblings were added before it meanwhile
    #[test]
    fn restore_closed_first_child_stays_first() {
        let (mut tree, uids) = flat(2);
        let root = tree.root();
        let a = tree.nodes[root].children[0];
        assert!(tree.close(a));
        let front = NodeUid::new();
        tree.restore_closed(root, closed(front, None, Vec::new()));
        tree.restore_closed(root, closed(uids[0], None, Vec::new()));
        assert_eq!(child_uids(&tree, root), [uids[0], front, uids[1]]);
    }

    /// With the previous sibling gone, it goes last
    #[test]
    fn restore_closed_prev_gone_goes_last() {
        let (mut tree, uids) = flat(3);
        let root = tree.root();
        let a = tree.nodes[root].children[0];
        assert!(tree.close(a));
        tree.restore_closed(root, closed(NodeUid::new(), Some(uids[0]), Vec::new()));
        let id = node_with_uid(&tree, uids[2]);
        assert!(tree.close(id));
        let restored = NodeUid::new();
        tree.restore_closed(root, closed(restored, Some(uids[2]), Vec::new()));
        assert_eq!(child_uids(&tree, root).last(), Some(&restored));
    }

    /// The run of siblings after it that were its children are adopted again, in order
    #[test]
    fn restore_closed_adopts_run_after_it() {
        let [x, p, c1, c2, c3, s1] = [(); 6].map(|()| NodeUid::new());
        let saved = SavedTree {
            children: [x, c3, c1, s1, c2]
                .map(|uid| tab_uid(uid, Vec::new()))
                .to_vec(),
            ..SavedTree::default()
        };
        let mut tree = new_tree(saved);
        let root = tree.root();
        let id = tree.restore_closed(root, closed(p, Some(x), vec![c1, c2, c3]));
        assert_eq!(child_uids(&tree, root), [x, p, s1, c2]);
        assert_eq!(child_uids(&tree, id), [c3, c1]);
        let adopted = tree.nodes[id].children[0];
        assert_eq!(tree.nodes[adopted].parent, Some(id));
    }

    /// A dissolved group is made again around its contents, and adopts its outer children
    #[test]
    fn restore_closed_rewraps_a_dissolved_group() {
        let [x, c1, c2, o1, s, p_uid, inner_uid] = [(); 7].map(|()| NodeUid::new());
        let saved = SavedTree {
            children: [x, c1, c2, o1, s]
                .map(|uid| tab_uid(uid, Vec::new()))
                .to_vec(),
            ..SavedTree::default()
        };
        let mut tree = new_tree(saved);
        let root = tree.root();
        let entry = Closed {
            tree: SavedTree {
                id: Some(p_uid),
                main: Some(SavedApplet::Spawner {
                    name: GroupApplet::SPAWNER.to_string(),
                    args: Vec::new(),
                    inner: Some(Box::new(SavedTree {
                        id: Some(inner_uid),
                        label: Some("P".to_string()),
                        ..SavedTree::default()
                    })),
                }),
                ..SavedTree::default()
            },
            contents: vec![c1, c2],
            ..closed(p_uid, Some(x), vec![o1])
        };
        let id = tree.restore_closed(root, entry);
        assert_eq!(child_uids(&tree, root), [x, p_uid, s]);
        assert_eq!(tree.nodes[id].uid, p_uid);
        assert_eq!(child_uids(&tree, id), [o1]);
        assert!(tree.nodes[id].main.is_some());
    }

    /// Nothing is adopted when the sibling after it wasn't its child
    #[test]
    fn restore_closed_adopts_nothing_when_next_isnt_former_child() {
        let [x, p, s, c] = [(); 4].map(|()| NodeUid::new());
        let saved = SavedTree {
            children: [x, s, c].map(|uid| tab_uid(uid, Vec::new())).to_vec(),
            ..SavedTree::default()
        };
        let mut tree = new_tree(saved);
        let root = tree.root();
        let id = tree.restore_closed(root, closed(p, Some(x), vec![c]));
        assert_eq!(child_uids(&tree, root), [x, p, s, c]);
        assert_eq!(child_uids(&tree, id), []);
    }

    /// The remembered child stays on its node when siblings before it close, are plucked or come back
    #[test]
    fn remembered_child_follows_its_node() {
        let (mut tree, uids) = flat(4);
        let root = tree.root();
        let remembered = |tree: &NodeTree| tree.nodes[tree.remembered_child(root).unwrap()].uid;
        tree.focus_path(&WorldTreePath(vec![Step::Child(2)]));
        tree.focus_path(&WorldTreePath::default());
        assert_eq!(remembered(&tree), uids[2]);
        assert!(tree.close(tree.nodes[root].children[0]));
        assert_eq!(remembered(&tree), uids[2], "after a close");
        tree.restore_closed(root, closed(uids[0], None, Vec::new()));
        assert_eq!(remembered(&tree), uids[2], "after a restore");
        tree.pluck(tree.nodes[root].children[1]).unwrap();
        assert_eq!(remembered(&tree), uids[2], "after a pluck");
        tree.check_invariants();
    }

    /// Counts the times it is asked to focus (`StandardEvent::Focus`)
    struct Focused(std::sync::mpsc::Sender<()>);
    impl crate::nodular_applet::StandardApplet for Focused {
        fn handle_standard_event(&mut self, _event: StandardEvent) {}

        fn get_window_standard_applet(&self, _size: DisplayContainerSize) -> UITree {
            UITree::leaf(UIElement::Nothing)
        }

        fn get_treeview(&self) -> WorldTree<String> {
            WorldTree::new_base(String::new())
        }

        fn focus(&mut self, _path: &WorldTreePath) {
            let _ = self.0.send(());
        }

        fn save(&self) -> Option<SavedApplet> {
            tab(Vec::new()).main
        }
    }

    fn hibernating_tab() -> NodularAppletInitializer {
        session::hibernate(tab(Vec::new()).main.unwrap())
    }

    /// A child leaving (closed or plucked) sends its parent's main to its root only if focus was under that
    /// child: focus inside the parent's main stays where it is
    #[test]
    fn a_child_leaving_keeps_focus_inside_its_parent() {
        let mut tree = new_tree(SavedTree::default());
        let (told, focused) = std::sync::mpsc::channel();
        let parent = tree
            .add_child(
                tree.root(),
                NodularAppletInitializer::new(move |_| Box::new(Focused(told))),
            )
            .unwrap();
        let [a, b, c] = [(); 3].map(|()| tree.add_child(parent, hibernating_tab()).unwrap());
        tree.focus(parent, true);
        assert!(tree.close(a));
        tree.pluck(b).unwrap();
        tree.focus(c, true);
        assert!(tree.close(c));
        assert_eq!(tree.focused_node(), parent);
        // its main ends, having handled what it was sent
        drop(tree);
        let timeout = std::time::Duration::from_secs(10);
        let mut count = 0;
        loop {
            match focused.recv_timeout(timeout) {
                Ok(()) => count += 1,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("the applet never ended"),
            }
        }
        assert_eq!(count, 1, "only the focused child's close");
    }

    /// A node put in another's place (a group around it, or what one dissolved into) is remembered like it was
    #[test]
    fn remembered_child_follows_a_replacement() {
        let (mut tree, uids) = flat(3);
        let root = tree.root();
        tree.focus_path(&WorldTreePath(vec![Step::Child(1)]));
        tree.focus_path(&WorldTreePath::default());
        let contents = tree.pluck(tree.nodes[root].children[2]).unwrap();
        tree.unwrap(tree.nodes[root].children[1], contents);
        let remembered = tree.remembered_child(root).unwrap();
        assert_eq!(tree.nodes[remembered].uid, uids[2]);
    }

    /// Where `node`'s pane is drawn in the zoom-out view now
    fn zoom_x(tree: &NodeTree, size: DisplayContainerSize, node: NodeId) -> i32 {
        let layout = tree.zoom_layout(tree.active_screen, size, 1.0).unwrap();
        layout
            .panes
            .iter()
            .find(|pane| pane.node == node)
            .unwrap()
            .rect[0]
    }

    /// Left/Right in the zoom-out view slide the center's row under its parent, which stays (#166)
    #[test]
    fn lateral_zoom_move_leaves_parent_still() {
        let event_loop = calloop::EventLoop::<()>::try_new().unwrap();
        let (spawn_client, attach_client) = client_spawners(
            &event_loop.handle(),
            Arc::new(RwLock::new(BTreeMap::new())),
            |(), _, _| {},
        );
        let (world, _calls) = calloop::channel::channel();
        let saved = SavedTree {
            children: vec![tab(vec![tab(Vec::new()), tab(Vec::new())]), tab(Vec::new())],
            ..SavedTree::default()
        };
        let mut tree = NodeTree::restore(saved, spawn_client, attach_client, world);
        let size = DisplayContainerSize::new(1600, 1000);
        tree.latest_size = Some(size);
        tree.focus_path(&WorldTreePath::default());
        let parent = tree.nodes[tree.root()].children[0];
        tree.move_zoom(Traversal::Child(0));
        tree.zoom.pan = None;
        let before = zoom_x(&tree, size, parent);
        tree.move_zoom(Traversal::Sibling(1));
        assert!(tree.zoom.pan.is_some(), "the row slides");
        assert_eq!(zoom_x(&tree, size, parent), before);
    }

    /// Switching from a zoomed-out screen to one showing a pane doesn't spring the zoom-out view (#167)
    #[test]
    fn switching_screens_doesnt_zoom() {
        let event_loop = calloop::EventLoop::<()>::try_new().unwrap();
        let (spawn_client, attach_client) = client_spawners(
            &event_loop.handle(),
            Arc::new(RwLock::new(BTreeMap::new())),
            |(), _, _| {},
        );
        let (world, _calls) = calloop::channel::channel();
        let saved = SavedTree {
            children: vec![tab(Vec::new())],
            ..SavedTree::default()
        };
        let mut tree = NodeTree::restore(saved, spawn_client, attach_client, world);
        tree.latest_size = Some(DisplayContainerSize::new(1600, 1000));
        tree.set_screen_count(2);
        tree.activate_screen(0);
        tree.focus_path(&WorldTreePath(vec![Step::Child(0)]));
        tree.update_layout();
        tree.activate_screen(1);
        tree.focus_path(&WorldTreePath::default());
        tree.update_layout();
        tree.zoom.anim = None;
        tree.activate_screen(0);
        tree.update_layout();
        assert!(tree.zoom.anim.is_none());
    }

    /// Each screen's zoom-out view keeps its own center (#169)
    #[test]
    fn screens_keep_their_zoom_center() {
        let mut tree = new_tree(SavedTree {
            children: vec![tab(Vec::new()), tab(Vec::new())],
            ..SavedTree::default()
        });
        tree.latest_size = Some(DisplayContainerSize::new(1600, 1000));
        tree.set_screen_count(2);
        tree.activate_screen(0);
        // zoomed out from the first
        tree.focus_path(&WorldTreePath(vec![Step::Child(0)]));
        tree.focus_path(&WorldTreePath::default());
        let [first, second] = [0, 1].map(|index| tree.nodes[tree.root()].children[index]);
        tree.activate_screen(1);
        tree.focus_path(&WorldTreePath::default());
        tree.move_zoom(Traversal::Sibling(1));
        assert_eq!(tree.zoom_center(1), Some(second));
        assert_eq!(tree.zoom_center(0), Some(first), "the other screen's stays");
        tree.activate_screen(0);
        assert_eq!(tree.zoom_center(0), Some(first));
        assert_eq!(tree.zoom_center(1), Some(second));
    }

    /// A group made on the second screen keeps its size there when it learns of the screens
    #[test]
    fn first_screen_views_size_the_active_screen() {
        let mut tree = new_tree(SavedTree {
            children: vec![tab(Vec::new())],
            ..SavedTree::default()
        });
        let size = DisplayContainerSize::new(1600, 1000);
        tree.handle_event(StandardEvent::UIEvent(UIEvent::WindowResized(size)));
        tree.set_screen_views(vec![None, Some(size)], 1);
        assert_eq!(tree.screen_size(1), Some(size));
        assert_eq!(tree.screen_size(0), None);
    }

    /// xorshift, so a failing seed replays
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }

        fn pick<T: Copy>(&mut self, items: &[T]) -> T {
            items[self.below(items.len())]
        }
    }

    fn random_tabs(rng: &mut Rng, depth: usize) -> Vec<SavedTree> {
        (0..rng.below(4))
            .map(|_| {
                let children = if depth == 0 {
                    Vec::new()
                } else {
                    random_tabs(rng, depth - 1)
                };
                SavedTree {
                    half: rng.below(4) == 0,
                    ..tab_uid(NodeUid::new(), children)
                }
            })
            .collect()
    }

    fn uids(tree: &NodeTree) -> std::collections::BTreeSet<NodeUid> {
        tree.nodes.values().map(|node| node.uid).collect()
    }

    /// Waits until every woken main published what it saves (a woken node is left out of `save` until then)
    fn settle(tree: &NodeTree) {
        for _ in 0..200 {
            let published = tree.nodes.values().all(|node| {
                node.hibernated.is_some()
                    || node
                        .main
                        .as_ref()
                        .is_none_or(|main| main.get_treeview().saved.is_some())
            });
            if published {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("a main never published");
    }

    /// One step of `random_edits_keep_the_tree`: edit `op` at `id`, checked where it promises something
    fn random_edit(
        tree: &mut NodeTree,
        rng: &mut Rng,
        op: usize,
        id: NodeId,
        gone: &[NodeId],
        context: &dyn Fn() -> String,
    ) {
        let ids: Vec<NodeId> = tree.nodes.keys().collect();
        let root = tree.root();
        let before = uids(tree);
        match op {
            0 => {
                let Some(plucked) = tree.pluck(id) else {
                    assert_eq!(id, root, "{}", context());
                    return;
                };
                let ids: Vec<NodeId> = tree.nodes.keys().collect();
                let parent = rng.pick(&ids);
                let position = match rng.below(3) {
                    0 => SpawnPosition::AppendChild,
                    _ => SpawnPosition::InsertChild {
                        child_index: rng.below(5),
                    },
                };
                let placed = tree.place(parent, position, plucked);
                assert_eq!(tree.focused_node(), placed, "{}", context());
                assert_eq!(uids(tree), before, "{}", context());
            }
            1 => {
                let target = rng.pick(&ids);
                let side = rng.pick(&[ZoomSide::Before, ZoomSide::After, ZoomSide::Below]);
                if id == root
                    || tree.contains(id, target)
                    || (target == root && side != ZoomSide::Below)
                {
                    return;
                }
                let focused = tree.focused_node();
                tree.move_node(id, target, side);
                assert_eq!(uids(tree), before, "{}", context());
                if !tree.contains(id, focused) {
                    assert_eq!(tree.focused_node(), focused, "focus moved: {}", context());
                }
            }
            2 => {
                let focused = tree.focused_node();
                tree.swap_sibling(id, rng.pick(&[-2, -1, 1, 3]));
                assert_eq!(tree.focused_node(), focused, "{}", context());
            }
            3 => {
                settle(tree);
                let saved = tree.save();
                let uid = tree.nodes[id].uid;
                if !tree.close(id) {
                    return;
                }
                let entry = history::entries()
                    .into_iter()
                    .find(|entry| entry.tree.id == Some(uid));
                let Some(entry) = entry else { return };
                history::take(entry.id);
                let parent = node_with_uid(tree, entry.ancestors[0]);
                tree.restore_closed(parent, entry);
                tree.check_invariants();
                assert_eq!(tree.save(), saved, "{}", context());
            }
            4 => {
                let path = tree.path_of(rng.pick(&ids)).unwrap();
                tree.focus_path(&WorldTreePath::from_tree_path(&path));
                assert_eq!(tree.node_at(&path), Some(tree.focused_node()));
            }
            // paths from a stale treeview
            5 => {
                let steps = (0..rng.below(4))
                    .map(|_| Step::Child(rng.below(4)))
                    .collect();
                tree.focus_path(&WorldTreePath(steps));
            }
            6 => {
                let path = TreeNodePath((0..rng.below(4)).map(|_| rng.below(4)).collect());
                tree.set_view_root(&path);
            }
            7 => tree.toggle_view_root(),
            8 => tree.toggle_collapsed(id),
            9 => tree.set_screen_count(1 + rng.below(3)),
            10 => tree.activate_screen(rng.below(3)),
            11 => tree.move_zoom(rng.pick(&[
                Traversal::Sibling(-1),
                Traversal::Sibling(1),
                Traversal::Parent,
                Traversal::Child(0),
            ])),
            12 => tree.toggle_half(id),
            _ => random_request(tree, rng, op, id, gone, context),
        }
    }

    /// The steps of `random_edit` that holders make for applets and the pointer
    fn random_request(
        tree: &mut NodeTree,
        rng: &mut Rng,
        op: usize,
        id: NodeId,
        gone: &[NodeId],
        context: &dyn Fn() -> String,
    ) {
        let ids: Vec<NodeId> = tree.nodes.keys().collect();
        let before = uids(tree);
        match op {
            13 => {
                let position = match rng.below(3) {
                    0 => SpawnPosition::AppendChild,
                    _ => SpawnPosition::InsertChild {
                        child_index: rng.below(5),
                    },
                };
                let focused = tree.focused_node();
                tree.add_child_at(id, position, hibernating_tab()).unwrap();
                assert_eq!(tree.focused_node(), focused, "focus moved: {}", context());
            }
            // a group dissolving into its contents (here another node's subtree)
            14 => {
                let other = rng.pick(&ids);
                if tree.contains(other, id) {
                    return;
                }
                let Some(contents) = tree.pluck(other) else {
                    return;
                };
                tree.unwrap(id, contents);
                assert_eq!(uids(tree).len(), before.len() - 1, "{}", context());
            }
            15 => {
                let position = [rng.below(1700) as f64, rng.below(1100) as f64];
                let kind = match rng.below(5) {
                    0 => MouseEventKind::Motion,
                    1 => MouseEventKind::Button {
                        button: ui::BTN_RIGHT,
                        pressed: true,
                    },
                    kind => MouseEventKind::Button {
                        button: ui::BTN_LEFT,
                        pressed: kind % 2 == 0,
                    },
                };
                let event = MouseEvent {
                    position,
                    kind,
                    time_msec: None,
                };
                if rng.below(4) == 0 {
                    tree.screen_mouse(rng.below(3), event);
                } else {
                    tree.handle_event(StandardEvent::UIEvent(UIEvent::Mouse(event)));
                }
                assert_eq!(uids(tree), before, "{}", context());
            }
            16 => {
                let size = rng.pick(&[0, 1, 7, 40, 1600]);
                tree.resize_screen(
                    rng.below(3),
                    (rng.below(5) != 0).then(|| DisplayContainerSize::new(size, size * 5 / 8)),
                );
            }
            17 => {
                let mut path =
                    || WorldTreePath::from_tree_path(&tree.path_of(rng.pick(&ids)).unwrap());
                let view = SwipeView {
                    vertical: false,
                    from: path(),
                    to: Some(path()),
                    progress: 0.25,
                    zoom: rng.below(2) == 0,
                };
                tree.set_swipe((rng.below(3) != 0).then_some(view));
            }
            18 => tree.deactivate(id),
            // a group made of the node and its descendants (here they just end)
            19 => {
                let path = tree.path_of(id).unwrap();
                let focused = tree.focused_node();
                let inside = tree.contains(id, focused);
                let (told, _) = std::sync::mpsc::channel();
                let wrapper = |subtree| {
                    NodularAppletInitializer::new(move |_| {
                        drop(subtree);
                        Box::new(Focused(told))
                    })
                };
                let new = tree.wrap(id, wrapper).unwrap();
                assert_eq!(tree.path_of(new), Some(path), "{}", context());
                let focus = if inside { new } else { focused };
                assert_eq!(tree.focused_node(), focus, "{}", context());
            }
            _ => {
                if let Some(&gone) = gone.first() {
                    gone_requests(tree, rng, gone);
                    assert_eq!(uids(tree), before, "{}", context());
                }
            }
        }
    }

    /// What a holder does with a request from an applet whose node is gone
    fn gone_requests(tree: &mut NodeTree, rng: &mut Rng, gone: NodeId) {
        tree.focus(gone, rng.below(2) == 0);
        let (parent, position) = tree.spawn_target(gone, rng.below(2) == 0);
        assert!(
            tree.add_child_at(parent, position, hibernating_tab())
                .is_none()
        );
        assert!(!tree.close(gone));
        assert!(tree.pluck(gone).is_none());
        tree.swap_sibling(gone, 1);
        tree.toggle_half(gone);
        tree.toggle_collapsed(gone);
        tree.set_inner_wl_focus(gone, None);
        tree.replace_applet(gone, hibernating_tab());
        tree.send_event(gone, StandardEvent::Deactivate);
        assert!(tree.path_of(gone).is_none());
        assert!(!tree.has_main(gone) && !tree.is_inner(gone) && !tree.holds_children(gone));
    }

    /// Random edits, as the treeview, keys, zoom-out drags, screens and history make them: the tree stays
    /// consistent, moves keep every node, a close undone right away gives the same tree back, and a saved tree
    /// restores to itself
    #[test]
    fn random_edits_keep_the_tree() {
        let size = DisplayContainerSize::new(1600, 1000);
        for seed in 1..=40_u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let saved = SavedTree {
                children: random_tabs(&mut rng, 3),
                ..SavedTree::default()
            };
            let mut tree = new_tree(saved);
            tree.latest_size = Some(size);
            let mut log = Vec::new();
            let mut gone = Vec::new();
            for _ in 0..150 {
                let ids: Vec<NodeId> = tree.nodes.keys().collect();
                let id = rng.pick(&ids);
                let op = rng.below(21);
                log.push(format!("{op} on {:?}", tree.path_of(id).unwrap().0));
                let context = || format!("seed {seed}: {log:#?}");
                random_edit(&mut tree, &mut rng, op, id, &gone, &context);
                gone.extend(ids.into_iter().filter(|&id| !tree.contains_node(id)));
                tree.check_invariants();
                assert_eq!(uids(&tree).len(), tree.nodes.len(), "{}", context());
                tree.update_view_root();
                assert!(
                    tree.contains(tree.view_root, tree.focused_node()),
                    "focus outside the view root: {}",
                    context()
                );
                tree.update_layout();
                assert!(
                    tree.pointer_grab
                        .is_none_or(|id| tree.panes.iter().any(|pane| pane.node == id)),
                    "a pane that isn't shown has the pointer: {}",
                    context()
                );
                let focused = tree.focused_node();
                let shown = tree.displayed_node_toward(focused, focused);
                for screen in 0..tree.screen_count() {
                    let panes = tree.screen_panes(screen);
                    assert_eq!(
                        panes.is_empty(),
                        tree.screen_size(screen).is_none(),
                        "{}",
                        context()
                    );
                    for pane in panes {
                        assert!(tree.contains_node(pane.node), "{}", context());
                    }
                    if screen == tree.active_screen && !panes.is_empty() {
                        assert!(
                            panes.iter().any(|pane| pane.node == shown),
                            "focus isn't shown: {}",
                            context()
                        );
                    }
                    // a screen that isn't shown is brought up to date once it is
                    let focus = tree.screen_focused_node(screen);
                    assert!(
                        panes.is_empty() || tree.contains(tree.screen_view_root(screen), focus),
                        "screen {screen}'s focus outside its view root: {}",
                        context()
                    );
                }
                tree.get_window(None);
                let _ = tree.zoom_window(tree.active_screen, size);
                tree.get_treeview();
                assert_eq!(
                    tree.node_at(&tree.get_focus_path().split_world().0),
                    Some(tree.focused_node())
                );
                for screen in 0..tree.screen_count() {
                    tree.get_screen_window(screen);
                    tree.get_view_treeview(screen);
                    tree.frames_panes(screen);
                    let limit = tree.screen_size(screen).map_or(0, |size| size.width);
                    for pane in tree.screen_panes(screen) {
                        assert!(pane.inner_size().width <= limit, "{pane:?}: {}", context());
                    }
                    tree.view_root_path(screen);
                    tree.view_parent(screen);
                    tree.screen_focus_path(screen);
                    tree.screen_focus_uids(screen);
                }
            }
            settle(&tree);
            let saved = tree.save();
            assert_eq!(new_tree(saved.clone()).save(), saved, "seed {seed}");
        }
    }
}
