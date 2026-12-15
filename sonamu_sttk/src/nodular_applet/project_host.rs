//! A loaded stored project (#112): its work space's applet (a `GroupApplet`) runs behind a host thread, in no tree.
//! Every link to it is a view (`LinkView`), whose screens are some of the project's, like monitors are (#60): each
//! link has its own focus and size. The project's requests go to the link used last; its damage to every link.

use crate::{
    nodular_applet::{
        Answer, AppletClient, AppletContext, AppletSpawnerRegistry, AppletWaker, NodeRequest,
        NodularAppletInitializer, StandardApplet, node_tree::group_color, project_link,
    },
    project_store::ProjectId,
    session,
};
use calloop::{
    EventLoop, LoopHandle, LoopSignal, RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use sonamu_common::sap::packets::AppIcon;
use sonamu_common::{
    command::{CommandResult, NodeUid, Value},
    sap::{
        client_handle::ClientHandle,
        detached::DetachedTree,
        packets::{
            AwaitedWl, NewWlSurface, NodeAction, OpenApplet, SpawnPosition, StandardEvent,
            StandardRequest, StateKind, Treeview,
        },
        session::SavedApplet,
        shared_state::SharedState,
    },
    utils::tree::world_tree::{WorldTree, WorldTreePath},
};
use sonamu_ui::{
    color::Color,
    display_units::DisplayContainerSize,
    ui_element::{UIElement, UITree},
    ui_event::{MouseEvent, MouseEventKind, UIEvent},
};
use std::{
    collections::HashMap,
    sync::{
        Arc, LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

/// How often a host saves its project (if it changed), besides when it unloads and before quitting
const SAVE_INTERVAL: Duration = Duration::from_secs(2);
/// A project without links unloads after this, unless one comes back (eg a link moving between worlds)
const UNLOAD_DELAY: Duration = Duration::from_secs(1);

type ViewId = u64;

/// A link's view to its project's host
enum ToHost {
    Attach {
        view: ViewId,
        to_view: mpsc::Sender<ToView>,
        waker: AppletWaker,
    },
    Detach(ViewId),
    Uid(ViewId, NodeUid),
    /// Its size on each of its holder's screens, and the active one
    Sizes {
        view: ViewId,
        sizes: Vec<Option<DisplayContainerSize>>,
        active: usize,
    },
    /// From its node, for the project; `activate`: it is being used, so the project's requests go to it
    Event {
        view: ViewId,
        event: StandardEvent,
        activate: bool,
    },
    /// It read the project's published state, so the project may publish again
    Read(StateKind),
}

/// A host's message to a link's view
enum ToView {
    Request(Box<NodeRequest>),
    Damage(StateKind),
    /// Where its screens start among the project's
    Offset(usize),
}

/// A loaded project's host, for its links
#[derive(Clone)]
struct HostHandle {
    to_host: calloop::channel::Sender<ToHost>,
    surface: SharedState<UITree>,
    treeview: SharedState<Treeview>,
    /// Its links, counted when handed this (under `HOSTS`), so it doesn't unload while one is still attaching
    links: Arc<AtomicUsize>,
}

static HOSTS: LazyLock<Mutex<HashMap<ProjectId, HostHandle>>> = LazyLock::new(Default::default);

/// The project's host, started (with the work space `work_space` makes) if it isn't loaded; `None` if it can't be
fn host(
    id: ProjectId,
    work_space: impl FnOnce() -> Option<NodularAppletInitializer>,
    applet_spawners: AppletSpawnerRegistry,
) -> Option<HostHandle> {
    let mut hosts = HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(host) = hosts.get(&id) {
        host.links.fetch_add(1, Ordering::Relaxed);
        return Some(host.clone());
    }
    let work_space = work_space()?;
    let (to_host, from_views) = calloop::channel::channel();
    let (shared_tx, shared_rx) = mpsc::channel();
    let links = Arc::new(AtomicUsize::new(1));
    let host_links = Arc::clone(&links);
    thread::spawn(move || {
        run_host(
            id,
            work_space,
            applet_spawners,
            from_views,
            &shared_tx,
            host_links,
        );
    });
    let (surface, treeview) = shared_rx.recv().ok()?;
    let host = HostHandle {
        to_host,
        surface,
        treeview,
        links,
    };
    hosts.insert(id, host.clone());
    Some(host)
}

/// Whether the project has a host
pub fn loaded(id: ProjectId) -> bool {
    HOSTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(&id)
}

/// Saves every loaded project (eg before quitting)
pub fn save_all() {
    let hosts = HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
    for host in hosts.values() {
        save(&host.treeview);
    }
}

/// Read and written in one step, so a save of an older state (eg the root's while the host's runs) never lands last
fn save(treeview: &SharedState<Treeview>) {
    static SAVING: Mutex<()> = Mutex::new(());
    let _saving = SAVING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(mut saved) = treeview.get().saved {
        project_link::flush(&mut saved);
    }
}

struct View {
    id: ViewId,
    to_view: mpsc::Sender<ToView>,
    waker: AppletWaker,
    /// At least one (`None` until its holder sizes it)
    sizes: Vec<Option<DisplayContainerSize>>,
    /// Below `sizes.len()`
    active: usize,
    uid: Option<NodeUid>,
    offset: usize,
}
impl View {
    fn send(&self, message: ToView) {
        let _ = self.to_view.send(message);
        self.waker.wake();
    }
}

struct Host {
    id: ProjectId,
    /// `None` once unloaded (the loop is stopping)
    project: Option<ClientHandle>,
    /// In link order: each one's `offset` is the screens of those before it
    views: Vec<View>,
    /// The view used last; `None` iff there are no views
    active: Option<ViewId>,
    /// The view whose pluck or place the project hasn't answered yet (its holder asks one at a time): the answer
    /// is for its node, whichever view is used meanwhile
    asked: Option<ViewId>,
    /// The project's last `ScreenViews`
    sent: Option<(Vec<Option<DisplayContainerSize>>, usize)>,
    /// Damage the project published that no view read yet (surface, treeview)
    unread: [bool; 2],
    /// `HostHandle::links`: at least `views.len()` (counted before a view attaches), so `unload` waits for a link
    /// handed the host but not attached yet
    links: Arc<AtomicUsize>,
    /// The pending `unload_later`
    unload_timer: Option<RegistrationToken>,
    signal: LoopSignal,
    loop_handle: LoopHandle<'static, Host>,
}

fn run_host(
    id: ProjectId,
    work_space: NodularAppletInitializer,
    applet_spawners: AppletSpawnerRegistry,
    from_views: calloop::channel::Channel<ToHost>,
    shared: &mpsc::Sender<(SharedState<UITree>, SharedState<Treeview>)>,
    links: Arc<AtomicUsize>,
) {
    let mut event_loop: EventLoop<Host> = EventLoop::try_new().unwrap();
    let client = Box::new(AppletClient {
        initializer: work_space,
        applet_spawners,
    });
    let project = ClientHandle::spawn_new_client(client, &event_loop.handle(), Host::route);
    let _ = shared.send(project.shared());
    let handle = event_loop.handle();
    handle
        .insert_source(from_views, |message, &mut (), host: &mut Host| {
            if let calloop::channel::Event::Msg(message) = message {
                host.handle(message);
            }
        })
        .unwrap();
    handle
        .insert_source(
            Timer::from_duration(SAVE_INTERVAL),
            |_, &mut (), host: &mut Host| {
                if let Some(project) = &host.project {
                    save(&project.shared().1);
                }
                TimeoutAction::ToDuration(SAVE_INTERVAL)
            },
        )
        .unwrap();
    let mut host = Host {
        id,
        project: Some(project),
        views: Vec::new(),
        active: None,
        asked: None,
        sent: None,
        unread: [false; 2],
        links,
        unload_timer: None,
        signal: event_loop.get_signal(),
        loop_handle: handle,
    };
    event_loop.run(None, &mut host, |_| {}).unwrap();
}

impl Host {
    fn view(&self, id: ViewId) -> Option<&View> {
        self.views.iter().find(|view| view.id == id)
    }

    fn view_mut(&mut self, id: ViewId) -> Option<&mut View> {
        self.views.iter_mut().find(|view| view.id == id)
    }

    fn send(&self, event: StandardEvent) {
        if let Some(project) = &self.project {
            project.send_event(event);
        }
    }

    /// A request from the project: damage for every view, an answer for the view that asked, the rest for the one
    /// used last
    fn route(request: NodeRequest, host: &mut Self) {
        if let NodeRequest::Standard(StandardRequest::Damage(kind)) = request {
            host.unread[kind as usize] = true;
            for view in &host.views {
                view.send(ToView::Damage(kind));
            }
            // no view reads it, so it's read now: the project keeps publishing (eg its latest, for unload's save)
            if host.views.is_empty() {
                host.handle(ToHost::Read(kind));
            }
            return;
        }
        let asked = match request {
            NodeRequest::Standard(StandardRequest::Plucked(_) | StandardRequest::Placed(_)) => {
                host.asked.take()
            }
            _ => None,
        };
        let view = asked.or(host.active).and_then(|id| host.view(id));
        if let Some(view) = view.or_else(|| host.views.first()) {
            view.send(ToView::Request(Box::new(request)));
        }
    }

    fn handle(&mut self, message: ToHost) {
        match message {
            ToHost::Attach {
                view: id,
                to_view,
                waker,
            } => {
                let view = View {
                    id,
                    to_view,
                    waker,
                    sizes: vec![None],
                    active: 0,
                    uid: None,
                    offset: 0,
                };
                // what it published while no view could read it
                for kind in [StateKind::Surface, StateKind::Treeview] {
                    if self.unread[kind as usize] {
                        view.send(ToView::Damage(kind));
                    }
                }
                self.views.push(view);
                if let Some(timer) = self.unload_timer.take() {
                    self.loop_handle.remove(timer);
                }
                self.active.get_or_insert(id);
                self.send_views();
            }
            ToHost::Detach(view) => {
                self.links.fetch_sub(1, Ordering::Relaxed);
                self.views.retain(|other| other.id != view);
                if self.active == Some(view) {
                    self.active = self.views.first().map(|view| view.id);
                    self.tell_uid();
                }
                if self.views.is_empty() {
                    // so it publishes its latest, which unloading saves
                    for kind in [StateKind::Surface, StateKind::Treeview] {
                        self.handle(ToHost::Read(kind));
                    }
                    self.unload_later();
                } else {
                    self.send_views();
                }
            }
            ToHost::Uid(view, uid) => {
                if let Some(view) = self.view_mut(view) {
                    view.uid = Some(uid);
                }
                self.tell_uid();
            }
            ToHost::Sizes {
                view,
                sizes,
                active,
            } => {
                if let Some(view) = self.view_mut(view) {
                    view.sizes = if sizes.is_empty() { vec![None] } else { sizes };
                    view.active = active.min(view.sizes.len() - 1);
                }
                self.send_views();
            }
            ToHost::Event {
                view,
                event,
                activate,
            } => {
                if activate && self.active != Some(view) {
                    self.active = Some(view);
                    self.send_views();
                    self.tell_uid();
                }
                if matches!(event, StandardEvent::Pluck(_) | StandardEvent::Place(..)) {
                    self.asked = Some(view);
                }
                if let Some(event) = self.on_project_screens(view, event) {
                    self.send(event);
                }
            }
            ToHost::Read(kind) => {
                if std::mem::take(&mut self.unread[kind as usize]) {
                    self.send(StandardEvent::DamageAck(kind));
                }
            }
        }
    }

    /// The project's active screen: the active view's active one
    fn active_screen(&self) -> usize {
        self.active
            .and_then(|id| self.view(id))
            .map_or(0, |view| view.offset + view.active)
    }

    /// A view's event with its screens as the project's (`None`: from no view, or for a screen the view doesn't
    /// have, eg sent before it had fewer: past its own are the next view's)
    fn on_project_screens(&self, view: ViewId, event: StandardEvent) -> Option<StandardEvent> {
        let view = self.view(view)?;
        let active = self.active_screen();
        let own = |screen: usize| (screen < view.sizes.len()).then_some(view.offset + screen);
        let mouse = |screen: usize, event: MouseEvent| {
            if screen == active {
                StandardEvent::UIEvent(UIEvent::Mouse(event))
            } else {
                StandardEvent::ScreenMouse(screen, event)
            }
        };
        Some(match event {
            StandardEvent::UIEvent(UIEvent::Mouse(event)) => {
                mouse(view.offset + view.active, event)
            }
            StandardEvent::ScreenMouse(screen, event) => mouse(own(screen)?, event),
            StandardEvent::FocusChain { screen, chain } => StandardEvent::FocusChain {
                screen: own(screen)?,
                chain,
            },
            event => event,
        })
    }

    /// Tells the project its screens (every view's, in order) and the active one, and each view where its start
    fn send_views(&mut self) {
        let mut offset = 0;
        for view in &mut self.views {
            if view.offset != offset {
                view.offset = offset;
                view.send(ToView::Offset(offset));
            }
            offset += view.sizes.len();
        }
        let sizes: Vec<_> = self
            .views
            .iter()
            .flat_map(|view| view.sizes.clone())
            .collect();
        let active = self.active_screen();
        let views = (sizes, active);
        if self.sent.as_ref() == Some(&views) || views.0.is_empty() {
            return;
        }
        let size = views.0.get(active).copied().flatten();
        self.send(StandardEvent::ScreenViews {
            sizes: views.0.clone(),
            active,
        });
        if let Some(size) = size {
            self.send(StandardEvent::UIEvent(UIEvent::WindowResized(size)));
        }
        self.sent = Some(views);
    }

    /// The project's node is the active view's (its keybinds' commands go there; the selector focuses it). What
    /// the project only tells its node when it changes, it tells again when its active screen does
    /// (`ScreenViews`, eg the focused wl surface: `NodeHolder::retell_wl_focus`)
    fn tell_uid(&self) {
        let uid = self
            .active
            .and_then(|id| self.view(id))
            .and_then(|view| view.uid);
        if let Some(uid) = uid {
            self.send(StandardEvent::NodeUid(uid));
        }
    }

    /// Unloads the project unless a view comes back meanwhile
    fn unload_later(&mut self) {
        if let Some(timer) = self.unload_timer.take() {
            self.loop_handle.remove(timer);
        }
        let timer = self
            .loop_handle
            .insert_source(Timer::from_duration(UNLOAD_DELAY), |_, &mut (), host| {
                host.unload_timer = None;
                host.unload();
                TimeoutAction::Drop
            })
            .unwrap();
        self.unload_timer = Some(timer);
    }

    /// Saved and stopped: its wl clients close
    fn unload(&mut self) {
        let mut hosts = HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
        // a link handed this host may not have attached yet
        if self.links.load(Ordering::Relaxed) > 0 {
            return;
        }
        if let Some(project) = self.project.take() {
            save(&project.shared().1);
            project.send_event(StandardEvent::Deactivate);
        }
        hosts.remove(&self.id);
        self.signal.stop();
    }
}

/// A link to a stored project: shows it like a monitor shows a tree (its screens are some of the project's)
pub struct LinkView {
    hook: AppletContext,
    project: ProjectId,
    id: ViewId,
    host: HostHandle,
    from_host: mpsc::Receiver<ToView>,
    offset: usize,
    /// Its holder's screens: its size on each and the active one; `multi` once told of several (`ScreenViews`)
    sizes: Vec<Option<DisplayContainerSize>>,
    active: usize,
    multi: bool,
    /// The project's, read when it changes
    published: Treeview,
    uid: Option<NodeUid>,
    /// It would be in its own project (`project_link::inside`), so it gave way to a broken link
    broken: bool,
}

impl LinkView {
    /// A link to the project, loading it (with the work space `work_space` makes, a `GroupApplet::project`)
    /// unless it is
    pub fn initializer(
        project: ProjectId,
        work_space: impl FnOnce() -> Option<NodularAppletInitializer> + Send + 'static,
    ) -> NodularAppletInitializer {
        NodularAppletInitializer::holding_children(move |hook| {
            let Some(host) = host(project, work_space, hook.applet_spawner_registry()) else {
                let label = format!("Couldn't open project {project}");
                return session::placeholder(project_link::saved(project, None), label).init(hook);
            };
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let (to_view, from_host) = mpsc::channel();
            let _ = host.to_host.send(ToHost::Attach {
                view: id,
                to_view,
                waker: hook.waker(),
            });
            let published = host.treeview.get();
            Box::new(Self {
                hook,
                project,
                id,
                host,
                from_host,
                offset: 0,
                sizes: vec![None],
                active: 0,
                multi: false,
                published,
                uid: None,
                broken: false,
            }) as Box<dyn StandardApplet>
        })
    }

    fn send(&self, event: StandardEvent, activate: bool) {
        let _ = self.host.to_host.send(ToHost::Event {
            view: self.id,
            event,
            activate,
        });
    }

    fn send_sizes(&self) {
        let _ = self.host.to_host.send(ToHost::Sizes {
            view: self.id,
            sizes: self.sizes.clone(),
            active: self.active,
        });
    }

    /// Its screens' share of something the project publishes per screen
    fn own<T: Clone>(&self, per_screen: &[T]) -> Vec<T> {
        per_screen
            .iter()
            .skip(self.offset)
            .take(self.sizes.len())
            .cloned()
            .collect()
    }

    /// The project's per-screen value on its active screen, else the whole project's
    fn on_active<T: Clone>(&self, per_screen: &[T], whole: &T) -> T {
        if self.published.screen_windows {
            per_screen
                .get(self.offset + self.active)
                .cloned()
                .unwrap_or_else(|| whole.clone())
        } else {
            whole.clone()
        }
    }
}

/// Whether the event is a use of the link, so the project's requests (and keys) go to it
fn activates(event: &StandardEvent) -> bool {
    let pressed =
        |event: &MouseEvent| matches!(event.kind, MouseEventKind::Button { pressed: true, .. });
    match event {
        StandardEvent::UIEvent(UIEvent::Key { .. }) | StandardEvent::FocusChanged(true) => true,
        StandardEvent::UIEvent(UIEvent::Mouse(event)) | StandardEvent::ScreenMouse(_, event) => {
            pressed(event)
        }
        StandardEvent::Swipe(swipe) => swipe.is_some(),
        _ => false,
    }
}

impl StandardApplet for LinkView {
    fn handle_standard_event(&mut self, standard_event: StandardEvent) {
        if self.broken {
            return;
        }
        match standard_event {
            StandardEvent::UIEvent(UIEvent::WindowResized(size)) => {
                if !self.multi {
                    self.sizes = vec![Some(size)];
                    self.active = 0;
                } else if let Some(screen) = self.sizes.get_mut(self.active) {
                    *screen = Some(size);
                }
                self.send_sizes();
            }
            StandardEvent::ScreenViews { sizes, active } => {
                self.multi = true;
                self.sizes = sizes;
                self.active = active;
                self.send_sizes();
            }
            // the project has its own
            StandardEvent::Directory(_) => {}
            event => {
                let activate = activates(&event);
                self.send(event, activate);
            }
        }
    }

    fn get_window_standard_applet(&self, _size: DisplayContainerSize) -> UITree {
        let _ = self.host.to_host.send(ToHost::Read(StateKind::Surface));
        let surface = self.host.surface.get();
        if !self.published.screen_windows {
            return surface;
        }
        let mut windows = self.own(&surface.into_children()).into_iter();
        if self.multi {
            UITree::new_container(windows.collect())
        } else {
            windows
                .nth(self.active)
                .unwrap_or_else(|| UITree::leaf(UIElement::Nothing))
        }
    }

    /// Only while the project draws one per screen too, else its one surface is the link's (`get_window_standard_applet`)
    fn screen_windows(&self) -> bool {
        self.multi && self.published.screen_windows
    }

    fn screen_frames_itself(&self) -> Vec<bool> {
        self.own(&self.published.screen_frames_itself)
    }

    fn screen_focus(&self) -> Vec<WorldTreePath> {
        self.own(&self.published.screen_focus)
    }

    fn screen_focus_uids(&self) -> Vec<Vec<NodeUid>> {
        self.own(&self.published.screen_focus_uids)
    }

    fn shown_at_once(&self) -> Vec<WorldTreePath> {
        self.published.shown_at_once.clone()
    }

    /// The project's own color too (its work space root's, at the link's row): the link saves no work space
    fn treeview_colors(&self) -> Vec<(WorldTreePath, Color)> {
        let own =
            group_color(self.published.saved.as_ref()).map(|color| (WorldTreePath::root(), color));
        own.into_iter()
            .chain(self.published.colors.iter().cloned())
            .collect()
    }

    fn treeview_links(&self) -> Vec<WorldTreePath> {
        self.published.links.clone()
    }

    fn treeview_app_icons(&self) -> Vec<(WorldTreePath, AppIcon)> {
        self.published.app_icons.clone()
    }

    fn zoom_focus(&self) -> Option<WorldTreePath> {
        self.published.zoom_focus.clone()
    }

    fn get_treeview(&self) -> WorldTree<String> {
        self.published.tree.clone()
    }

    fn get_focus_path(&self) -> WorldTreePath {
        self.on_active(&self.published.screen_focus, &self.published.focus)
    }

    fn is_traversing(&self) -> bool {
        self.published.traversing
    }

    fn frames_itself(&self) -> bool {
        self.on_active(
            &self.published.screen_frames_itself,
            &self.published.frames_itself,
        )
    }

    fn focus(&mut self, path: &WorldTreePath) {
        self.send(StandardEvent::Focus(path.clone()), true);
    }

    fn toggle_collapsed(&mut self, path: &WorldTreePath) {
        self.send(StandardEvent::ToggleCollapsed(path.clone()), true);
    }

    fn node_action(&mut self, path: &WorldTreePath, action: NodeAction) {
        self.send(StandardEvent::NodeAction(path.clone(), action), true);
    }

    /// The project answers (`StandardRequest::Plucked`, through the host)
    fn pluck(&mut self, path: &WorldTreePath) -> Answer<Option<DetachedTree>> {
        self.send(StandardEvent::Pluck(Some(path.clone())), true);
        Answer::Later
    }

    fn place(
        &mut self,
        path: &WorldTreePath,
        position: SpawnPosition,
        tree: DetachedTree,
    ) -> Answer<Result<(), DetachedTree>> {
        self.send(
            StandardEvent::Place(Some(path.clone()), position, Box::new(tree)),
            true,
        );
        Answer::Later
    }

    /// Only this link closes; the project unloads with its last one
    fn close_requested(&mut self, _with_children: bool) -> bool {
        true
    }

    fn take_wl_surface(&mut self, surface: NewWlSurface) -> Result<(), Box<NewWlSurface>> {
        self.send(StandardEvent::WlSurfaceRegistered(surface), true);
        Ok(())
    }

    fn take_open(&mut self, open: OpenApplet) -> Result<(), OpenApplet> {
        self.send(StandardEvent::Open(open), true);
        Ok(())
    }

    fn save(&self) -> Option<SavedApplet> {
        Some(project_link::saved(self.project, None))
    }

    fn awaiting_wl(&self) -> Vec<AwaitedWl> {
        self.published.awaiting_wl.clone()
    }

    fn command(&mut self, name: &str, args: Vec<Value>) -> CommandResult {
        let (reply, answer) = mpsc::channel();
        self.send(
            StandardEvent::Command {
                name: name.to_string(),
                args,
                reply,
            },
            false,
        );
        answer
            .recv_timeout(Duration::from_secs(1))
            .unwrap_or_else(|_| Err(format!("project {} didn't answer", self.project)))
    }

    fn wake(&mut self) {
        while let Ok(message) = self.from_host.try_recv() {
            match message {
                ToView::Request(request) => self.hook.request(*request),
                ToView::Damage(StateKind::Surface) => self.hook.damage_window(),
                ToView::Damage(StateKind::Treeview) => {
                    let published = self.host.treeview.get();
                    // its window is drawn by it (eg a link closing takes the project from two screens to one),
                    // and the project's surface may have been read before
                    if published.screen_windows != self.published.screen_windows {
                        self.hook.damage_window();
                    }
                    self.published = published;
                    let _ = self.host.to_host.send(ToHost::Read(StateKind::Treeview));
                    self.hook.damage_treeview();
                }
                ToView::Offset(offset) => {
                    self.offset = offset;
                    self.hook.damage_window();
                    self.hook.damage_treeview();
                }
            }
        }
    }

    /// Learns its node, and gives way to a broken link if it is in its own project
    fn update(&mut self) {
        let Some(uid) = self.hook.uid().filter(|_| !self.broken) else {
            return;
        };
        if self.uid != Some(uid) {
            self.uid = Some(uid);
            project_link::set_link(uid, Some(self.project));
            let _ = self.host.to_host.send(ToHost::Uid(self.id, uid));
        }
        if project_link::unlink_if_inside(uid, self.project) {
            self.broken = true;
            self.hook
                .request(NodeRequest::Replace(project_link::broken_initializer()));
        }
    }
}

impl Drop for LinkView {
    fn drop(&mut self) {
        if let Some(uid) = self.uid {
            project_link::set_link(uid, None);
        }
        let _ = self.host.to_host.send(ToHost::Detach(self.id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host without a project, for what it does with its views
    fn host() -> (EventLoop<'static, Host>, Host) {
        let event_loop = EventLoop::try_new().unwrap();
        let host = Host {
            id: ProjectId::ROOT,
            project: None,
            views: Vec::new(),
            active: None,
            asked: None,
            sent: None,
            unread: [false; 2],
            links: Arc::default(),
            unload_timer: None,
            signal: event_loop.get_signal(),
            loop_handle: event_loop.handle(),
        };
        (event_loop, host)
    }

    /// Attaches a view with this many screens
    fn attach(host: &mut Host, view: ViewId, screens: usize) -> mpsc::Receiver<ToView> {
        let (to_view, from_host) = mpsc::channel();
        let (waker, _woken) = calloop::channel::channel();
        host.handle(ToHost::Attach {
            view,
            to_view,
            waker: AppletWaker(waker),
        });
        host.handle(ToHost::Sizes {
            view,
            sizes: vec![None; screens],
            active: 0,
        });
        from_host
    }

    /// Each view's screens are a range of the project's, in link order; a screen past a view's own isn't the
    /// next view's
    #[test]
    fn views_screens_are_their_own() {
        let (_event_loop, mut host) = host();
        let _first = attach(&mut host, 1, 1);
        let second = attach(&mut host, 2, 2);
        assert!(matches!(second.try_iter().last(), Some(ToView::Offset(1))));
        let on = |screen| {
            let motion = MouseEvent {
                position: [0.0; 2],
                kind: MouseEventKind::Motion,
                time_msec: None,
            };
            StandardEvent::ScreenMouse(screen, motion)
        };
        assert!(matches!(
            host.on_project_screens(2, on(1)),
            Some(StandardEvent::ScreenMouse(2, _))
        ));
        // the active view's active screen is the project's
        assert!(matches!(
            host.on_project_screens(1, on(0)),
            Some(StandardEvent::UIEvent(UIEvent::Mouse(_)))
        ));
        assert!(host.on_project_screens(1, on(1)).is_none());
        assert!(host.on_project_screens(3, on(0)).is_none());
    }
    /// The project's answer to a pluck goes to the view that asked, though another was used meanwhile; its other
    /// requests go to the one used last
    #[test]
    fn answers_go_to_the_view_that_asked() {
        let (_event_loop, mut host) = host();
        let [first, second] = [1, 2].map(|view| attach(&mut host, view, 1));
        let event = |view, event| ToHost::Event {
            view,
            event,
            activate: true,
        };
        host.handle(event(1, StandardEvent::Pluck(None)));
        host.handle(event(2, StandardEvent::FocusChanged(true)));
        let got = |view: &mpsc::Receiver<ToView>| {
            (view.try_iter())
                .filter_map(|message| match message {
                    ToView::Request(request) => Some(*request),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        Host::route(StandardRequest::Plucked(None).into(), &mut host);
        Host::route(NodeRequest::FocusSelf, &mut host);
        assert!(matches!(
            got(&first)[..],
            [NodeRequest::Standard(StandardRequest::Plucked(None))]
        ));
        assert!(matches!(got(&second)[..], [NodeRequest::FocusSelf]));
    }
}
