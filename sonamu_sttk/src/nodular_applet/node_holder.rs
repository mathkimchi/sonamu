//! What the root and groups share: holding a `NodeTree` of clients, and pluck and place, node requests
//! and wl surfaces on top of it.

use crate::{
    nodular_applet::{
        AppletClient, AppletSpawnerRegistry, NodeRequest, NodularAppletInitializer,
        WrapInitializer,
        group_applet::GroupApplet,
        history,
        node_tree::{AttachClient, NodeId, NodeTree, SpawnClient},
        project_manager,
    },
    standard_keybinds::{Browser, browser, terminal},
};
use calloop::LoopHandle;
use sonamu_common::{
    command::{self, CommandResult, NodeCall, Value},
    sap::{
        client_handle::ClientHandle,
        detached::{DetachedClient, DetachedTree},
        packets::{
            NewApplet, NewWlSurface, NodeAction, OpenApplet, SpawnPosition, StandardEvent,
            StandardRequest, WlSurfaceId,
        },
    },
    settings,
    utils::tree::world_tree::WorldTreePath,
};

/// A pluck or place the holder is waiting on a node's applet for
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pending {
    Pluck(NodeId),
    Place(NodeId),
}

/// Runs and attaches applets on `event_loop`; their requests go to `on_request`, tagged with their node
pub fn client_spawners<Data: 'static>(
    event_loop: &LoopHandle<'static, Data>,
    applet_spawners: AppletSpawnerRegistry,
    on_request: fn(&mut Data, NodeId, NodeRequest),
) -> (SpawnClient, AttachClient) {
    let spawn_client: SpawnClient = {
        let event_loop = event_loop.clone();
        Box::new(move |id, initializer| {
            let client = Box::new(AppletClient {
                initializer,
                applet_spawners: applet_spawners.clone(),
            });
            ClientHandle::spawn_new_client(client, &event_loop, move |request, data: &mut Data| {
                on_request(data, id, request);
            })
        })
    };
    let attach_client: AttachClient = {
        let event_loop = event_loop.clone();
        Box::new(move |id, client: DetachedClient| {
            client.attach(&event_loop, move |request, data: &mut Data| {
                on_request(data, id, request);
            })
        })
    };
    (spawn_client, attach_client)
}

/// Holds a tree of nodes, for the root (whose node is the runner) or an applet like a group (whose node is in another tree).
/// Its node doesn't know: it only sees the holder's published state and requests.
///
/// Paths it is given and sends are of its tree.
pub struct NodeHolder {
    pub tree: NodeTree,
    /// Sends to the holder's node
    send: Box<dyn Fn(StandardRequest)>,
    /// Its tree is a group's contents, whose root stands for the applet itself
    group: bool,
    /// The working directory of programs started in this tree (`NodeRequest::Run`); the runner's if `None`.
    /// Set with `set_directory`, so the tree's applets hear of it
    pub directory: Option<std::path::PathBuf>,
    /// For `NodeAction::Spawn` (eg a file manager)
    applet_spawners: AppletSpawnerRegistry,
    /// Where the next new wl surface goes, for a program `NodeAction::Spawn` started: under the node, or
    /// (`true`) right after it. By node, not index, as its siblings may change before the window comes.
    wl_target: Option<(NodeId, bool)>,

    /// At most one at a time, since the holder's node sends one at a time. Stays if its applet never answers
    /// (it ended while asked): the holder's node then waits for good
    pending: Option<Pending>,
    /// Plucked after the event batch: detaching a client inside its own request callback panics
    to_pluck: Option<NodeId>,
    /// Wrapped after the event batch, for the same reason
    to_wrap: Option<(NodeId, WrapInitializer)>,
    /// Last sent with `StandardRequest::WlKeyboardFocus`. Only changes are sent, so the holder's node keeps the
    /// last one: the runner (`wl_target`), or a node (`inner_wl_focus`, which moves with it when plucked)
    focused_wl_surface: Option<WlSurfaceId>,
    /// Its node may not have the last one sent (`retell_wl_focus`), so the next is sent whatever it is
    wl_focus_untold: bool,
    /// A group's root was closed, so the group should give its contents back
    pub dissolve: bool,
    /// An applet asked to quit everything; the holder passes it on after the batch
    pub quit: bool,
}
impl NodeHolder {
    pub fn new(
        tree: NodeTree,
        send: Box<dyn Fn(StandardRequest)>,
        group: bool,
        applet_spawners: AppletSpawnerRegistry,
    ) -> Self {
        Self {
            tree,
            send,
            group,
            directory: None,
            applet_spawners,
            wl_target: None,
            pending: None,
            to_pluck: None,
            to_wrap: None,
            focused_wl_surface: None,
            wl_focus_untold: false,
            dissolve: false,
            quit: false,
        }
    }

    /// Tells every applet in the tree (`StandardEvent::Directory`)
    pub fn set_directory(&mut self, directory: Option<std::path::PathBuf>) {
        if directory == self.directory {
            return;
        }
        self.directory = directory;
        for id in self.tree.with_main() {
            self.tree
                .send_event(id, StandardEvent::Directory(self.directory.clone()));
        }
    }

    fn send(&self, request: StandardRequest) {
        (self.send)(request);
    }

    /// A path inside the node's applet, as a path of the holder's treeview
    pub fn full_path(&self, id: NodeId, inner: &WorldTreePath) -> Option<WorldTreePath> {
        Some(WorldTreePath::join(&self.tree.path_of(id)?, inner))
    }

    pub fn focus(&mut self, path: &WorldTreePath) {
        self.tree.focus_path(path);
        self.tree.wake_focused();
    }

    /// Collapses or expands what `path` points at: the node, or something inside its applet
    pub fn toggle_collapsed(&mut self, path: &WorldTreePath) {
        self.tree.toggle_collapsed_path(path);
    }

    /// Plucks at `path` (`None`: at the focus) and answers with `Plucked`.
    /// The path's node is in this tree, and the rest (if any) is inside its applet.
    pub fn start_pluck(&mut self, path: Option<&WorldTreePath>) {
        let path = path.cloned().unwrap_or_else(|| self.tree.get_focus_path());
        let (node_path, inner) = path.split_world();
        let Some(id) = self.tree.node_at(&node_path) else {
            self.send(StandardRequest::Plucked(None));
            return;
        };

        // the applet may have something closer; it answers with `Plucked`.
        // Without a running applet (eg a container) it would never answer.
        if let Some(inner) = inner
            && self
                .tree
                .try_send_event(id, StandardEvent::Pluck(Some(inner)))
                .is_ok()
        {
            self.pending = Some(Pending::Pluck(id));
        } else {
            self.to_pluck = Some(id);
        }
    }

    /// Run after each batch of events
    pub fn finish(&mut self) {
        if let Some(id) = self.to_pluck.take() {
            // `None` for the root
            let plucked = self.tree.pluck(id);
            self.send(StandardRequest::Plucked(plucked));
        }
        if let Some((id, wrapper)) = self.to_wrap.take() {
            let directory = self.directory.clone();
            self.tree.wrap(id, |subtree| wrapper(subtree, directory));
        }
        #[cfg(test)]
        self.tree.check_invariants();
    }

    /// A UI event for the tree; a standard keybind on the selected node is done as if its applet asked,
    /// except that its applet is asked to close rather than closed (eg a wl client may refuse).
    /// Returns what the holder's own node should do instead, like `handle_node_request`.
    pub fn handle_ui_event(&mut self, event: StandardEvent) -> Option<NodeRequest> {
        self.tree.handle_event(event);
        self.do_zoom_action();
        self.tree.wake_focused();
        let (id, request) = self.tree.take_keybind_request()?;
        if matches!(request, NodeRequest::Close) {
            self.request_close(id, false);
            return None;
        }
        self.handle_node_request(id, request)
    }

    /// Asks the node's applet to close (eg a wl client may refuse); a node without one closes now
    fn request_close(&mut self, id: NodeId, with_children: bool) {
        if self.tree.has_main(id) {
            self.tree
                .send_event(id, StandardEvent::CloseRequest { with_children });
        } else {
            self.handle_node_request(id, NodeRequest::Close);
        }
    }

    /// Does what was chosen in the zoom-out view's right-click menu, if anything
    pub fn do_zoom_action(&mut self) {
        if let Some((id, action)) = self.tree.take_zoom_action()
            && let Some(path) = self.tree.path_of(id)
        {
            self.node_action(&WorldTreePath::from_tree_path(&path), action);
        }
    }

    /// Does the action to the path's node, or passes it on to its applet if the path goes into it
    pub fn node_action(&mut self, path: &WorldTreePath, action: NodeAction) {
        let (node_path, inner) = path.split_world();
        let Some(id) = self.tree.node_at(&node_path) else {
            return;
        };
        // a new child of a node holding its children goes inside it
        let inner = inner.or_else(|| {
            (matches!(action, NodeAction::Spawn { sibling: false, .. })
                && self.tree.holds_children(id))
            .then(WorldTreePath::root)
        });
        if let Some(inner) = inner {
            // so a spawned program's window is passed in there
            if matches!(action, NodeAction::Spawn { .. }) {
                self.tree.focus(id, true);
            }
            self.tree
                .send_event(id, StandardEvent::NodeAction(inner, action));
            return;
        }
        match action {
            NodeAction::Close => self.request_close(id, false),
            NodeAction::CloseWithChildren => {
                let subtree = self.tree.subtree(id);
                history::group(subtree.iter().map(|&id| self.tree.uid(id)));
                // children before their parents
                for id in subtree.into_iter().rev() {
                    self.request_close(id, true);
                }
            }
            NodeAction::Deactivate => self.tree.deactivate(id),
            NodeAction::MakeGroup => {
                self.handle_node_request(id, NodeRequest::Wrap(GroupApplet::wrapper()));
            }
            NodeAction::Spawn { applet, sibling } => self.spawn(id, applet, sibling),
        }
    }

    /// Adds the applet under the node or after it, focused inside.
    /// A program's window goes there when it arrives.
    pub(super) fn spawn(&mut self, id: NodeId, applet: NewApplet, sibling: bool) {
        let initializer = match applet {
            NewApplet::Terminal => return self.run_at(id, sibling, &terminal()),
            NewApplet::Browser => match browser() {
                Browser::Program(program) => return self.run_at(id, sibling, &program),
                Browser::Applet(applet) => self.initializer(applet, &[]),
            },
            NewApplet::Group => Some(GroupApplet::empty(self.directory.clone())),
            NewApplet::Projects => self.initializer(project_manager::SPAWNER, &[]),
            NewApplet::FileManager => {
                let directory = self
                    .directory
                    .as_ref()
                    .map(|directory| directory.to_string_lossy().into_owned());
                let args: Vec<&str> = directory.as_deref().into_iter().collect();
                self.initializer("file_manager", &args)
            }
        };
        if let Some(initializer) = initializer {
            self.add_focused(id, sibling, initializer);
        }
    }

    /// Starts the program; its window goes under the node or (`sibling`) after it when it arrives
    fn run_at(&mut self, id: NodeId, sibling: bool, program: &str) {
        if self.run(program) {
            self.wl_target = Some((id, sibling));
        }
    }

    /// Runs the applet as the node's last child or (`sibling`) right after it, focused inside
    fn add_focused(&mut self, id: NodeId, sibling: bool, initializer: NodularAppletInitializer) {
        let (parent, position) = self.tree.spawn_target(id, sibling);
        if let Some(new) = self.tree.add_child_at(parent, position, initializer) {
            self.tree.focus(new, true);
        }
    }

    /// Like `add_wl_surface`: into the focused node's main if focus is inside it
    /// (it may take it or give it back with `NodeRequest::Open`), otherwise under the focused node
    pub fn open(&mut self, open: OpenApplet) {
        let id = self.tree.focused_node();
        // the focused node's main, if it has one
        if self.tree.is_inner(id) {
            match self.tree.try_send_event(id, StandardEvent::Open(open)) {
                Ok(()) => {}
                // its main has ended (eg it panicked)
                Err(StandardEvent::Open(open)) => self.open_under(id, &open),
                Err(_) => unreachable!("the event is given back as is"),
            }
        } else {
            self.open_under(id, &open);
        }
    }

    /// With what opens it (`opener`), like `open`; relative to the tree's directory
    pub fn open_file(&mut self, file: &std::path::Path) -> Result<(), String> {
        let file = match &self.directory {
            Some(directory) => directory.join(file),
            None => file.to_path_buf(),
        };
        let opener = crate::opener::resolve(&file)
            .ok_or_else(|| format!("nothing opens {}", file.display()))?;
        let directory = self.directory.clone();
        crate::opener::run(opener, directory.as_deref(), |open| self.open(open))
    }

    /// As the node's last child, focused inside. It's in this tree's directory unless `args` say otherwise.
    fn open_under(&mut self, parent: NodeId, open: &OpenApplet) {
        self.open_at(parent, false, open);
    }

    /// As the node's last child or (`sibling`) right after it, focused inside
    fn open_at(&mut self, id: NodeId, sibling: bool, OpenApplet { applet, args }: &OpenApplet) {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        if let Some(initializer) = self.initializer(applet, &args) {
            self.add_focused(id, sibling, initializer);
        }
    }

    /// From the applet registered under `applet`
    fn initializer(&self, applet: &str, args: &[&str]) -> Option<NodularAppletInitializer> {
        let spawner = self.applet_spawners.read().unwrap().get(applet).cloned();
        let initializer = spawner.and_then(|spawner| spawner.create_initializer(args));
        if initializer.is_none() {
            log::warn!("No {applet} to spawn with {args:?}");
        }
        initializer
    }

    /// Starts the program in the tree's directory without waiting for it; whether it started
    fn run(&self, program: &str) -> bool {
        self.run_with(program, &[])
    }

    fn run_with(&self, program: &str, args: &[&str]) -> bool {
        let mut command = crate::command_hub::program_command(program, args);
        if let Some(directory) = &self.directory {
            command.current_dir(directory);
        }
        sonamu_common::spawn_reaped(&mut command)
            .inspect_err(|err| log::warn!("Failed to start {program}: {err}"))
            .is_ok()
    }

    /// Places at the deepest node along the path's node in this tree (`None`: at the focus),
    /// asking its applet first if the path goes into it
    pub fn start_place(
        &mut self,
        path: Option<&WorldTreePath>,
        mut position: SpawnPosition,
        mut tree: DetachedTree,
    ) {
        let path = path.cloned().unwrap_or_else(|| self.tree.get_focus_path());
        let (node_path, mut inner) = path.split_world();
        let (id, exact) = self.tree.closest_node_at(&node_path);
        // the path's node is gone (the treeview the drop was aimed in is older): the position was among its
        // children, so where it lands instead it is the last
        if !exact {
            position = SpawnPosition::AppendChild;
        }
        // into the inner tree of the path's last node; if that's deeper, its holder converts it
        if let SpawnPosition::InsertInner { child_index } = position
            && inner.is_none()
        {
            inner = Some(WorldTreePath::root());
            position = SpawnPosition::InsertChild { child_index };
        }
        // onto a node holding its children: inside it
        if position == SpawnPosition::AppendChild && exact && self.tree.holds_children(id) {
            inner.get_or_insert_with(WorldTreePath::root);
        }

        if exact && let Some(inner) = inner {
            match self.tree.try_send_event(
                id,
                StandardEvent::Place(Some(inner), position, Box::new(tree)),
            ) {
                Ok(()) => {
                    self.pending = Some(Pending::Place(id));
                    return;
                }
                // no running applet (eg a container, as the treeview the drop was aimed in is older), so the
                // node takes it, as its last child like one an applet gives back: the position was in the applet
                Err(StandardEvent::Place(_, _, given_back)) => {
                    tree = *given_back;
                    position = SpawnPosition::AppendChild;
                }
                Err(_) => unreachable!("the event is given back as is"),
            }
        }
        self.tree.place(id, position, tree);
        self.send(StandardRequest::Placed(None));
    }

    /// To the restored tile awaiting it, if any. Otherwise into the focused node's main if focus is inside it
    /// (it may take it or give it back with `AddWlSurface`), otherwise under the focused node.
    pub fn add_wl_surface(&mut self, surface: NewWlSurface) {
        let Err(surface) = self.tree.claim_wl_surface(surface) else {
            return;
        };
        let surface = *surface;
        if let Some((id, sibling)) = self
            .wl_target
            .take()
            .filter(|&(id, _)| self.tree.contains_node(id))
        {
            let (parent, position) = self.tree.spawn_target(id, sibling);
            self.tree.add_wl_surface_at(parent, position, surface);
            return;
        }
        let id = self.tree.focused_node();
        // the focused node's main, if it has one
        if self.tree.is_inner(id) {
            match self
                .tree
                .try_send_event(id, StandardEvent::WlSurfaceRegistered(surface))
            {
                Ok(()) => {}
                // its main has ended (eg it panicked): the window would never be shown
                Err(StandardEvent::WlSurfaceRegistered(surface)) => {
                    self.tree.add_wl_surface(id, surface);
                }
                Err(_) => unreachable!("the event is given back as is"),
            }
        } else {
            self.tree.add_wl_surface(id, surface);
        }
    }

    /// Tells the holder's node if focus moved onto or off a wl surface. Run after each batch of events.
    pub fn update_wl_focus(&mut self) {
        // groups only get events while focused, and wake in those
        if !self.group {
            self.tree.wake_focused();
        }
        let focused_wl_surface = self.tree.focused_wl_surface();
        let untold = std::mem::take(&mut self.wl_focus_untold);
        if untold || focused_wl_surface != self.focused_wl_surface {
            self.focused_wl_surface = focused_wl_surface;
            self.send(StandardRequest::WlKeyboardFocus(focused_wl_surface));
        }
    }

    /// The holder's node is another than the one told the focused wl surface (eg a project's other link, when it
    /// is the one used): the next `update_wl_focus` tells it, changed or not
    pub const fn retell_wl_focus(&mut self) {
        self.wl_focus_untold = true;
    }

    /// A command for the tree (`uid: None`) or one of its nodes; one that isn't a node command goes on to the
    /// node's applet (`StandardEvent::Command`). Returns what the holder's own node should do instead, like
    /// `handle_node_request`.
    pub fn handle_node_call(
        &mut self,
        NodeCall {
            uid,
            name,
            args,
            max,
            reply,
        }: NodeCall,
    ) -> Option<NodeRequest> {
        let Some(uid) = uid else {
            let effect = command::tree_effect(&name);
            let _ = reply.send(if effect > max {
                Err(effect.above(&name, max))
            } else {
                self.tree_command(&name, &args)
            });
            return None;
        };
        let Some(id) = self.tree.node_by_uid(uid) else {
            let _ = reply.send(Err(command::gone()));
            return None;
        };
        let effect = command::node_effect(&name)
            .unwrap_or_else(|| command::applet_effect(&self.tree.applet_type(id), &name));
        if effect > max {
            let _ = reply.send(Err(effect.above(&name, max)));
            return None;
        }
        let (result, request) = match self.node_command(id, &name, &args) {
            Some(Ok((value, request))) => (Ok(value), request),
            Some(Err(err)) => (Err(err), None),
            None => {
                if let Err(err) = command::check(&self.tree.applet_type(id), &name, &args) {
                    let _ = reply.send(Err(err));
                    return None;
                }
                let event = StandardEvent::Command { name, args, reply };
                if let Err(StandardEvent::Command { reply, .. }) =
                    self.tree.try_send_event(id, event)
                {
                    let _ = reply.send(Err(command::NO_APPLET.to_string()));
                }
                return None;
            }
        };
        let _ = reply.send(result);
        request
    }

    /// A command for the tree itself (see `.claude/COMMANDS.md`)
    fn tree_command(&mut self, name: &str, args: &[Value]) -> CommandResult {
        match name {
            // and whether focus is inside its main (`command::focus`)
            "focus" => {
                let id = self.tree.focused_node();
                Ok(Value::List(vec![
                    Value::Node(self.tree.uid(id)),
                    Value::Bool(self.tree.is_inner(id)),
                ]))
            }
            "root" => Ok(Value::Node(self.tree.uid(self.tree.root()))),
            "spawn" => self.spawn_command(args).map(|()| Value::Nil),
            "open" => {
                let applet = command::string_arg(args, 0)?.to_string();
                let args = command::strings_arg(args, 1)?;
                self.open(OpenApplet { applet, args });
                Ok(Value::Nil)
            }
            "open_file" => {
                let file = std::path::PathBuf::from(command::string_arg(args, 0)?);
                self.open_file(&file).map(|()| Value::Nil)
            }
            "quit" => {
                self.quit = true;
                Ok(Value::Nil)
            }
            "reload_settings" => {
                // the program may take a while
                std::thread::spawn(settings::reload);
                Ok(Value::Nil)
            }
            _ => Err(command::unknown(name)),
        }
    }

    /// The `spawn` command: starts the program (and its args) in the tree's directory
    fn spawn_command(&self, args: &[Value]) -> Result<(), String> {
        let program = command::string_arg(args, 0)?;
        let program_args = command::strings_arg(args, 1)?;
        let program_args: Vec<&str> = program_args.iter().map(String::as_str).collect();
        if self.run_with(program, &program_args) {
            Ok(())
        } else {
            Err(format!("couldn't start {program}"))
        }
    }

    /// A node command (see `.claude/COMMANDS.md`), and what the holder's own node should do;
    /// `None` if it isn't one
    fn node_command(
        &mut self,
        id: NodeId,
        name: &str,
        args: &[Value],
    ) -> Option<Result<(Value, Option<NodeRequest>), String>> {
        let request =
            |holder: &mut Self, request| Ok((Value::Nil, holder.handle_node_request(id, request)));
        Some(match name {
            "close" => {
                self.request_close(id, false);
                Ok((Value::Nil, None))
            }
            "focus" => request(self, NodeRequest::FocusSelf),
            // hidden: only the root's keybind sends it (a history entry's id), not in `NODE_COMMANDS`
            command::RESTORE_CLOSED => (|| {
                let entry =
                    history::take_pending((command::number_arg(args, 0)? as i64).cast_unsigned())
                        .ok_or("that closed node was already restored")?;
                let restored = self.tree.restore_closed(id, entry);
                Ok((
                    Value::Nil,
                    self.handle_node_request(restored, NodeRequest::FocusSelf),
                ))
            })(),
            "add_child" | "add_sibling" => (|| {
                let applet = command::string_arg(args, 0)?;
                let applet_args = command::strings_arg(args, 1)?;
                let applet_args: Vec<&str> = applet_args.iter().map(String::as_str).collect();
                let initializer = self
                    .initializer(applet, &applet_args)
                    .ok_or_else(|| format!("no applet {applet} for {applet_args:?}"))?;
                let (parent, position) = self.tree.spawn_target(id, name == "add_sibling");
                let new = self
                    .tree
                    .add_child_at(parent, position, initializer)
                    .ok_or("couldn't add it")?;
                Ok((Value::Node(self.tree.uid(new)), None))
            })(),
            "swap_sibling" => command::number_arg(args, 0)
                .and_then(|offset| request(self, NodeRequest::SwapSibling(offset as isize))),
            "toggle_half" => request(self, NodeRequest::ToggleHalf),
            // in this tree's directory (unlike the root tree's `spawn`, for keybinds in groups)
            "spawn" => self.spawn_command(args).map(|()| (Value::Nil, None)),
            // its window goes right after the node (in its parent's tree's directory)
            "spawn_sibling" => command::string_arg(args, 0)
                .and_then(|program| request(self, NodeRequest::RunSibling(program.to_owned()))),
            "quit" => request(self, StandardRequest::Quit.into()),
            "wrap_group" => request(self, NodeRequest::Wrap(GroupApplet::wrapper())),
            "parent" => Ok((
                self.tree
                    .parent(id)
                    .map_or(Value::Nil, |parent| Value::Node(self.tree.uid(parent))),
                None,
            )),
            "children" => Ok((
                Value::List(
                    self.tree
                        .children(id)
                        .iter()
                        .map(|&child| Value::Node(self.tree.uid(child)))
                        .collect(),
                ),
                None,
            )),
            "type" => Ok((Value::String(self.tree.applet_type(id)), None)),
            "title" => Ok((Value::String(self.tree.applet_title(id)), None)),
            _ => return None,
        })
    }

    /// The node's applet answered the pluck passed in to it (`start_pluck`)
    fn plucked(&mut self, id: NodeId, plucked: Option<DetachedTree>) {
        if self.pending != Some(Pending::Pluck(id)) {
            log::warn!("Unexpected `Plucked` from {id:?}; dropping it");
            return;
        }
        self.pending = None;
        match plucked {
            Some(plucked) => self.send(StandardRequest::Plucked(Some(plucked))),
            // nothing inside, so the node itself
            None => self.to_pluck = Some(id),
        }
    }

    /// The node's applet answered the place passed in to it (`start_place`)
    fn placed(&mut self, id: NodeId, given_back: Option<DetachedTree>) {
        if self.pending != Some(Pending::Place(id)) {
            log::warn!("Unexpected `Placed` from {id:?}; dropping it");
            return;
        }
        self.pending = None;
        // the applet couldn't, so it becomes the node's child
        if let Some(tree) = given_back {
            self.tree.place(id, SpawnPosition::AppendChild, tree);
        }
        self.send(StandardRequest::Placed(None));
    }

    /// From the node's main. Returns what the holder's own node should do instead.
    pub fn handle_node_request(&mut self, id: NodeId, request: NodeRequest) -> Option<NodeRequest> {
        match request {
            NodeRequest::Standard(StandardRequest::Damage(_)) => self.tree.damage(),
            // eg Ctrl+Shift+Q; quits everything, after the batch (so the root can save first)
            NodeRequest::Standard(StandardRequest::Quit) => self.quit = true,
            // the main is a holder too
            NodeRequest::Standard(StandardRequest::WlKeyboardFocus(surface_id)) => {
                self.tree.set_inner_wl_focus(id, surface_id);
            }
            NodeRequest::Standard(StandardRequest::Plucked(plucked)) => {
                self.plucked(id, plucked);
            }
            NodeRequest::Standard(StandardRequest::Placed(given_back)) => {
                self.placed(id, given_back);
            }
            NodeRequest::Standard(StandardRequest::GetSettings) => self.tree.send_event(
                id,
                StandardEvent::SettingsChanged(Box::new(settings::Settings::clone(
                    &settings::get(),
                ))),
            ),
            // only the root sends these
            NodeRequest::Standard(
                StandardRequest::BarState(_)
                | StandardRequest::BarCommand { .. }
                | StandardRequest::SavedBrightness(_),
            ) => {}
            // the applet's path is inside its inner tree
            NodeRequest::Standard(StandardRequest::RequestPluck(path)) => {
                if let Some(path) = self.full_path(id, &path) {
                    self.send(StandardRequest::RequestPluck(path));
                }
            }
            NodeRequest::Standard(StandardRequest::RequestPlace(path, position)) => {
                if let Some(path) = self.full_path(id, &path) {
                    self.send(StandardRequest::RequestPlace(path, position));
                }
            }
            NodeRequest::AddChild(initializer) => {
                self.tree.add_child(id, initializer);
            }
            // one that is gone (eg a wl window asking for focus as its tile closes) has nothing to focus
            NodeRequest::FocusSelf if !self.tree.contains_node(id) => {}
            // and the holder's node likewise
            NodeRequest::FocusSelf => {
                self.tree.focus(id, true);
                return Some(NodeRequest::FocusSelf);
            }
            // the root of a group's inner tree stands for the group, which closes into its contents
            NodeRequest::Close if self.group && id == self.tree.root() => self.dissolve = true,
            NodeRequest::Close => {
                self.tree.close(id);
            }
            NodeRequest::SwapSibling(shift) => self.tree.swap_sibling(id, shift),
            // the root of a group's inner tree stands for the group
            NodeRequest::ToggleHalf if self.group && id == self.tree.root() => {
                return Some(NodeRequest::ToggleHalf);
            }
            NodeRequest::ToggleHalf => self.tree.toggle_half(id),
            // it is a group already
            NodeRequest::Wrap(_) if self.group && id == self.tree.root() => {}
            NodeRequest::Wrap(wrapper) => self.to_wrap = Some((id, wrapper)),
            NodeRequest::Unwrap(tree) => self.tree.unwrap(id, tree),
            NodeRequest::Run(program) => {
                self.run(&program);
            }
            // the root of a group's inner tree stands for the group
            NodeRequest::RunSibling(program) if self.group && id == self.tree.root() => {
                return Some(NodeRequest::RunSibling(program));
            }
            NodeRequest::RunSibling(program) => {
                if self.run(&program) {
                    self.wl_target = Some((id, true));
                }
            }
            NodeRequest::OpenSibling(open) if self.group && id == self.tree.root() => {
                return Some(NodeRequest::OpenSibling(open));
            }
            // given back by a node that closed meanwhile: where a new one goes now
            NodeRequest::Open(open) | NodeRequest::OpenSibling(open)
                if !self.tree.contains_node(id) =>
            {
                self.open(open);
            }
            NodeRequest::AddWlSurface(surface) if !self.tree.contains_node(id) => {
                self.add_wl_surface(surface);
            }
            NodeRequest::OpenSibling(open) => self.open_at(id, true, &open),
            NodeRequest::AddWlSurface(surface) => self.tree.add_wl_surface(id, surface),
            NodeRequest::Open(open) => self.open_under(id, &open),
            NodeRequest::GetDirectory => self
                .tree
                .send_event(id, StandardEvent::Directory(self.directory.clone())),
            NodeRequest::StartWl(wl) => self.tree.start_wl(id, &wl),
            NodeRequest::Replace(initializer) => self.tree.replace_applet(id, initializer),
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nodular_applet::{AppletSpawner, AppletSpawnerTrait};
    use sonamu_common::sap::{
        packets::Treeview,
        raw_client_initializer::RawClientInitializer,
        session::{SavedApplet, SavedTree},
        shared_state::SharedState,
    };
    use sonamu_common::utils::tree::world_tree::Step;
    use sonamu_ui::ui_element::UITree;
    use std::{
        cell::RefCell,
        collections::BTreeMap,
        rc::Rc,
        sync::{Arc, RwLock},
    };

    /// A node with a main (hibernating, so nothing runs)
    fn tab() -> SavedTree {
        SavedTree {
            main: Some(SavedApplet::Spawner {
                name: "tab".to_string(),
                args: Vec::new(),
                inner: None,
            }),
            ..SavedTree::default()
        }
    }

    /// A holder of a container with three tabs
    fn three_tabs() -> (calloop::EventLoop<'static, ()>, NodeHolder, [NodeId; 3]) {
        three_tabs_sending(Box::new(|_| {}), false)
    }

    /// `three_tabs`, as the root's or a `group`'s, whose requests to its node go to `send`
    fn three_tabs_sending(
        send: Box<dyn Fn(StandardRequest)>,
        group: bool,
    ) -> (calloop::EventLoop<'static, ()>, NodeHolder, [NodeId; 3]) {
        let event_loop = calloop::EventLoop::<()>::try_new().unwrap();
        let spawners = Arc::new(RwLock::new(BTreeMap::new()));
        let (spawn_client, attach_client) =
            client_spawners(&event_loop.handle(), spawners.clone(), |(), _, _| {});
        let (world, _calls) = calloop::channel::channel();
        let saved = SavedTree {
            children: vec![tab(), tab(), tab()],
            ..SavedTree::default()
        };
        let tree = NodeTree::restore(saved, spawn_client, attach_client, world);
        let holder = NodeHolder::new(tree, send, group, spawners);
        let &[a, b, c] = holder.tree.children(holder.tree.root()) else {
            panic!("three tabs");
        };
        (event_loop, holder, [a, b, c])
    }

    /// A client that has ended, like an applet that panicked
    struct Ended;
    impl RawClientInitializer<NodeRequest> for Ended {
        fn init(
            self: Box<Self>,
            _surface: SharedState<UITree>,
            _treeview: SharedState<Treeview>,
            _event_queue: calloop::channel::Channel<StandardEvent>,
            _request_sender: calloop::channel::Sender<NodeRequest>,
        ) {
        }
    }

    /// Makes "tab"s; only for holders that never run them
    struct TabSpawner;
    impl AppletSpawnerTrait for TabSpawner {
        fn create_initializer(&self, _args: &[&str]) -> Option<NodularAppletInitializer> {
            Some(NodularAppletInitializer::new(|_| unreachable!("never run")))
        }

        fn duplicate(&self) -> AppletSpawner {
            Box::new(Self)
        }
    }

    /// Like `three_tabs`, but every main in the tree has ended; "tab" can be opened
    fn three_ended_tabs() -> (NodeHolder, [NodeId; 3]) {
        let event_loop = calloop::EventLoop::<()>::try_new().unwrap();
        let spawners: AppletSpawnerRegistry = Arc::new(RwLock::new(BTreeMap::from([(
            "tab".to_string(),
            Box::new(TabSpawner) as AppletSpawner,
        )])));
        let (_, attach_client) =
            client_spawners(&event_loop.handle(), spawners.clone(), |(), _, _| {});
        let handle = event_loop.handle();
        let spawn_client: SpawnClient = Box::new(move |_, _| {
            ClientHandle::spawn_new_client(Box::new(Ended), &handle, |_: NodeRequest, ()| {})
        });
        let (world, _calls) = calloop::channel::channel();
        let saved = SavedTree {
            children: vec![tab(), tab(), tab()],
            ..SavedTree::default()
        };
        let tree = NodeTree::restore(saved, spawn_client, attach_client, world);
        let holder = NodeHolder::new(tree, Box::new(|_| {}), false, spawners);
        let &[a, b, c] = holder.tree.children(holder.tree.root()) else {
            panic!("three tabs");
        };
        for id in [a, b, c] {
            while holder
                .tree
                .try_send_event(id, StandardEvent::Deactivate)
                .is_ok()
            {
                std::thread::yield_now();
            }
        }
        (holder, [a, b, c])
    }

    fn open_tab() -> OpenApplet {
        OpenApplet {
            applet: "tab".to_string(),
            args: Vec::new(),
        }
    }

    fn wl_surface(id: u64) -> NewWlSurface {
        let (wl_request_queue, _requests) = calloop::channel::channel();
        let (_events, wl_event_queue) = calloop::channel::channel();
        NewWlSurface {
            surface_id: WlSurfaceId::from_u64(id),
            wl_request_queue,
            wl_event_queue,
            pid: None,
            app_id: None,
        }
    }

    /// A program's window started beside a node goes right after it, even if siblings before it closed meanwhile
    #[test]
    fn program_sibling_follows_its_node() {
        let (_event_loop, mut holder, [a, b, c]) = three_tabs();
        holder.handle_node_request(b, NodeRequest::RunSibling("true".to_string()));
        holder.tree.close(a);
        holder.add_wl_surface(wl_surface(1));
        let children = holder.tree.children(holder.tree.root());
        assert_eq!((children[0], children[2]), (b, c));
        holder.tree.check_invariants();
    }

    /// An applet asking for focus is passed up, but not once its node is gone (eg a wl window as its tile closes)
    #[test]
    fn gone_node_doesnt_focus_its_holder() {
        let (_event_loop, mut holder, [a, b, _]) = three_tabs();
        holder.tree.close(a);
        assert!(
            holder
                .handle_node_request(a, NodeRequest::FocusSelf)
                .is_none()
        );
        assert!(matches!(
            holder.handle_node_request(b, NodeRequest::FocusSelf),
            Some(NodeRequest::FocusSelf)
        ));
    }

    /// The wl surface a main (eg a group) said is focused inside it is still known after its node is plucked and
    /// placed: the main only tells changes
    #[test]
    fn inner_wl_focus_moves_with_its_node() {
        let (_event_loop, mut holder, [a, _, c]) = three_tabs();
        let surface = WlSurfaceId::from_u64(7);
        holder.handle_node_request(a, StandardRequest::WlKeyboardFocus(Some(surface)).into());
        holder.tree.focus(a, true);
        assert_eq!(holder.tree.focused_wl_surface(), Some(surface));
        let plucked = holder.tree.pluck(a).unwrap();
        assert_eq!(holder.tree.focused_wl_surface(), None);
        holder.tree.place(c, SpawnPosition::AppendChild, plucked);
        assert_eq!(holder.tree.focused_wl_surface(), Some(surface));
        holder.tree.check_invariants();
    }

    /// A new window or applet for a focused main that has ended isn't lost: its node gets it
    #[test]
    fn ended_main_gives_back_what_it_is_passed() {
        let (mut holder, [a, ..]) = three_ended_tabs();
        holder.tree.focus(a, true);
        holder.add_wl_surface(wl_surface(1));
        assert_eq!(holder.tree.children(a).len(), 1);
        holder.tree.focus(a, true);
        holder.open(open_tab());
        assert_eq!(holder.tree.children(a).len(), 2);
        holder.tree.check_invariants();
    }

    /// What an applet gives back after its node closed goes where a new one would: at the focus
    #[test]
    fn gone_node_gives_back_to_the_focus() {
        let (mut holder, [a, b, _]) = three_ended_tabs();
        holder.tree.close(a);
        holder.tree.focus(b, true);
        holder.handle_node_request(a, NodeRequest::AddWlSurface(wl_surface(1)));
        assert_eq!(holder.tree.children(b).len(), 1);
        holder.tree.focus(b, true);
        holder.handle_node_request(a, NodeRequest::Open(open_tab()));
        holder.tree.focus(b, true);
        holder.handle_node_request(a, NodeRequest::OpenSibling(open_tab()));
        assert_eq!(holder.tree.children(b).len(), 3);
        holder.tree.check_invariants();
    }
    /// A drop aimed among the inner children of a node that has no applet (any more), or under a node that is
    /// gone, is the last child of where it lands: its position was for another list
    #[test]
    fn place_that_cant_go_where_aimed_appends() {
        let (_event_loop, mut holder, [a, b, c]) = three_tabs();
        let root = holder.tree.root();
        let position = SpawnPosition::InsertInner { child_index: 0 };
        holder.start_place(
            Some(&WorldTreePath::root()),
            position,
            DetachedTree::default(),
        );
        let gone = WorldTreePath(vec![Step::Child(9)]);
        let position = SpawnPosition::InsertChild { child_index: 1 };
        holder.start_place(Some(&gone), position, DetachedTree::default());
        assert_eq!(holder.tree.children(root)[..3], [a, b, c]);
        assert_eq!(holder.tree.children(root).len(), 5);
        holder.tree.check_invariants();
    }

    /// Only changes of the focused wl surface are told, unless the holder's node may be another
    #[test]
    fn wl_focus_is_told_again_when_asked() {
        let told = Rc::new(RefCell::new(Vec::new()));
        let send = {
            let told = Rc::clone(&told);
            Box::new(move |request| {
                if let StandardRequest::WlKeyboardFocus(surface) = request {
                    told.borrow_mut().push(surface);
                }
            })
        };
        let (_event_loop, mut holder, [a, ..]) = three_tabs_sending(send, true);
        let surface = Some(WlSurfaceId::from_u64(7));
        holder.handle_node_request(a, StandardRequest::WlKeyboardFocus(surface).into());
        holder.tree.focus(a, true);
        holder.update_wl_focus();
        holder.update_wl_focus();
        assert_eq!(*told.borrow(), [surface]);
        holder.retell_wl_focus();
        holder.update_wl_focus();
        holder.update_wl_focus();
        assert_eq!(*told.borrow(), [surface, surface]);
    }
}
