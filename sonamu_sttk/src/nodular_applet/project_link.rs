//! Links to stored projects (#112, `.claude/SESSIONS.md`): a link's node is a view (`project_host::LinkView`) of its
//! loaded project. Saved as `Spawner { SPAWNER, [id] }`; the project's work space (a `GroupApplet` with its id,
//! saved with its tree as inner) goes to the store (`flush`). Also where nodes are (`inside`), to break cycles.

use crate::{
    nodular_applet::{
        AppletSpawner, AppletSpawnerTrait, NodularAppletInitializer,
        group_applet::GroupApplet,
        project_host::{self, LinkView},
    },
    project_store::{Place, ProjectId, ProjectMeta, ProjectStore, projects_path},
    session,
    ui::tree_list::DropZone,
};
use sonamu_common::{
    command::NodeUid,
    sap::{
        detached::DetachedTree,
        session::{SavedApplet, SavedTree},
    },
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

/// A link's spawner name; args: its project's id, then (while restoring, `mark_ancestors`) the projects it is in
pub const SPAWNER: &str = "link";
/// A link that would have been inside its own project
pub const BROKEN_SPAWNER: &str = "broken_link";
const BROKEN_LABEL: &str = "Link replaced to break cycle";
const ROOT_NAME: &str = "Root";

/// What was last written for each project, so unchanged ones aren't written again
static WRITTEN: LazyLock<Mutex<HashMap<ProjectId, (ProjectMeta, SavedTree)>>> =
    LazyLock::new(Default::default);

pub fn store() -> Option<ProjectStore> {
    projects_path().map(ProjectStore::new)
}

/// What holds a world (a tree of nodes): a project (its work space; the root's world is the root project's), or
/// the node whose applet holds it (eg a group's)
#[derive(Debug, Clone, Copy)]
pub enum WorldParent {
    Project(ProjectId),
    Node(NodeUid),
}

/// Where nodes are, for `inside`. Each holder's thread keeps its own entries; a node is entered into a world only
/// after its pluck from the one before was answered, so the worlds nest as the trees do (as they were at some
/// point).
#[derive(Default)]
struct Worlds {
    /// Each node's world (`NodeTree::world_id`). A plucked node keeps its old one until it's placed (a dropped one
    /// for good), so meanwhile `inside` looks up from where it was.
    node_world: HashMap<NodeUid, u64>,
    parents: HashMap<u64, WorldParent>,
    /// Links' nodes, with their projects
    links: HashMap<NodeUid, ProjectId>,
    /// The root node of each top world (the root's, by its world id), which never closes
    roots: HashMap<u64, NodeUid>,
}
static WORLDS: LazyLock<Mutex<Worlds>> = LazyLock::new(Default::default);

fn worlds() -> std::sync::MutexGuard<'static, Worlds> {
    WORLDS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The node is in the world now
pub fn enter_world(uid: NodeUid, world: u64) {
    worlds().node_world.insert(uid, world);
}

pub fn leave_world(uid: NodeUid) {
    worlds().node_world.remove(&uid);
}

pub fn set_world_parent(world: u64, parent: WorldParent) {
    worlds().parents.insert(world, parent);
}

pub fn forget_world(world: u64) {
    let mut worlds = worlds();
    worlds.parents.remove(&world);
    worlds.roots.remove(&world);
}

/// The world (the root's) is the whole world: its root node never closes (`is_world_root`)
pub fn set_world_root(world: u64, uid: NodeUid) {
    worlds().roots.insert(world, uid);
}

/// Whether the node is the root of the whole world (eg the root's group, which mustn't dissolve)
pub fn is_world_root(uid: NodeUid) -> bool {
    worlds().roots.values().any(|&root| root == uid)
}

/// The node is a link to the project (`None`: no longer)
pub fn set_link(uid: NodeUid, project: Option<ProjectId>) {
    let mut worlds = worlds();
    match project {
        Some(project) => worlds.links.insert(uid, project),
        None => worlds.links.remove(&uid),
    };
}

/// The node of some link to the project, if one is open
pub fn open_link(project: ProjectId) -> Option<NodeUid> {
    (worlds().links.iter())
        .find(|&(_, &target)| target == project)
        .map(|(&link, _)| link)
}

/// Whether the node is in the project's work space: up through the worlds it's in, and every link showing a project
/// on the way (a link in its own project would show it inside itself, without end)
pub fn inside(uid: NodeUid, project: ProjectId) -> bool {
    inside_of(&worlds(), uid, project)
}

/// A link that is `inside` its own project stops being one, in the same step, so links in a cycle don't all break
pub fn unlink_if_inside(uid: NodeUid, project: ProjectId) -> bool {
    let mut worlds = worlds();
    let inside = inside_of(&worlds, uid, project);
    if inside {
        worlds.links.remove(&uid);
    }
    inside
}

/// Ends whatever is entered: each node is looked up from once (`seen`)
fn inside_of(worlds: &Worlds, uid: NodeUid, project: ProjectId) -> bool {
    let mut stack = vec![uid];
    let mut seen = HashSet::new();
    while let Some(uid) = stack.pop() {
        if !seen.insert(uid) {
            continue;
        }
        let Some(parent) = worlds
            .node_world
            .get(&uid)
            .and_then(|world| worlds.parents.get(world))
        else {
            continue;
        };
        match *parent {
            WorldParent::Node(holder) => stack.push(holder),
            WorldParent::Project(id) if id == project => return true,
            WorldParent::Project(id) => stack.extend(
                (worlds.links.iter())
                    .filter(|&(_, &target)| target == id)
                    .map(|(&link, _)| link),
            ),
        }
    }
    false
}

/// Whether the project has a host (`project_host`)
pub fn loaded(id: ProjectId) -> bool {
    project_host::loaded(id)
}

/// Moves the dragged project (with its sub-projects) to where it was dropped on `to`, in the store's latest tree
/// (others may have changed it); the error says why not
pub fn move_project(id: ProjectId, to: ProjectId, zone: DropZone) -> Result<(), String> {
    let store = store().ok_or("No project store")?;
    let mut tree = store.load_tree();
    if tree.find(id).is_none() || tree.find(to).is_none() {
        return Err(GONE.to_string());
    }
    if !tree.move_to(id, to, place(zone)) {
        return Err("Can't move it into itself".to_string());
    }
    store
        .save_tree(&tree)
        .map_err(|err| format!("Couldn't move it: {err}"))
}

/// A new project named `name` where a drag of `+ New project` was dropped on `to`
pub fn create_at(to: ProjectId, zone: DropZone, name: &str) -> Result<ProjectId, String> {
    let store = store().ok_or("No project store")?;
    let meta = ProjectMeta {
        name: name.to_string(),
        ..ProjectMeta::default()
    };
    let mut tree = store.load_tree();
    if to == ProjectId::ROOT || tree.find(to).is_none() {
        return Err(GONE.to_string());
    }
    let id = store
        .create(&mut tree, ProjectId::ROOT, &meta)
        .map_err(|err| format!("Couldn't make it: {err}"))?;
    // can't fail: `to` is in the tree, not the root, and outside the new project
    tree.move_to(id, to, place(zone));
    store
        .save_tree(&tree)
        .map_err(|err| format!("Couldn't place it: {err}"))?;
    Ok(id)
}

/// A drop on a project another manager (or overview) removed meanwhile
const GONE: &str = "That project is gone (changed elsewhere)";

const fn place(zone: DropZone) -> Place {
    match zone {
        DropZone::Top => Place::Before,
        DropZone::Middle => Place::Inside,
        DropZone::Bottom => Place::After,
    }
}

/// A link to `id`, with its work space if loaded
pub fn saved(id: ProjectId, inner: Option<SavedTree>) -> SavedApplet {
    SavedApplet::Spawner {
        name: SPAWNER.to_string(),
        args: vec![id.to_string()],
        inner: inner.map(Box::new),
    }
}

/// The project a saved link is to
pub fn target(saved: &SavedApplet) -> Option<ProjectId> {
    match saved {
        SavedApplet::Spawner { name, args, .. } if name == SPAWNER => args.first()?.parse().ok(),
        _ => None,
    }
}

/// The project's name in the store
pub fn name(id: ProjectId) -> Option<String> {
    Some(meta(id)?.name)
}

/// The project's icon in the store, if it picked one
pub fn icon(id: ProjectId) -> Option<String> {
    meta(id)?.icon
}

/// Read again after `META_AGE`, since the treeview asks often (eg for an unloaded link's icon)
fn meta(id: ProjectId) -> Option<ProjectMeta> {
    type Read = HashMap<ProjectId, (Instant, Option<ProjectMeta>)>;
    static READ: LazyLock<Mutex<Read>> = LazyLock::new(Default::default);
    const META_AGE: Duration = Duration::from_secs(2);
    let mut read = READ.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((at, meta)) = read.get(&id)
        && at.elapsed() < META_AGE
    {
        return meta.clone();
    }
    let meta = store()?.load_meta(id);
    read.insert(id, (Instant::now(), meta.clone()));
    meta
}

/// `flush`es every saved applet in the tree
pub fn flush_tree(tree: &mut SavedTree) {
    flush_tree_with(tree, &mut write);
}

/// Writes a saved link's work space (and its project's name, directory, icon, color) to the store and takes it
/// out, leaving the link alone (`[id]`); also those of links inside it (eg in a group)
pub fn flush(saved: &mut SavedApplet) {
    flush_with(saved, &mut write);
}

type Write<'a> = &'a mut dyn FnMut(ProjectId, ProjectMeta, SavedTree);

fn flush_tree_with(tree: &mut SavedTree, write: Write) {
    if let Some(main) = &mut tree.main {
        flush_with(main, write);
    }
    for child in &mut tree.children {
        flush_tree_with(child, write);
    }
}

fn flush_with(saved: &mut SavedApplet, write: Write) {
    let SavedApplet::Spawner { name, args, inner } = saved else {
        return;
    };
    if name == SPAWNER {
        // the projects it's in are only for restoring (`mark_ancestors`)
        args.truncate(1);
    }
    let Some(contents) = inner.as_deref_mut() else {
        return;
    };
    flush_tree_with(contents, write);
    if name != SPAWNER {
        return;
    }
    let Some(id) = args.first().and_then(|id| id.parse().ok()) else {
        return;
    };
    let Some(mut workspace) = inner.take() else {
        return;
    };
    let meta = ProjectMeta {
        name: workspace.label.take().unwrap_or_default(),
        directory: workspace.directory.take(),
        icon: workspace.icon.take(),
        color: workspace.color.take(),
    };
    write(id, meta, *workspace);
}

fn write(id: ProjectId, meta: ProjectMeta, workspace: SavedTree) {
    if let Some(store) = store() {
        write_to(&store, id, meta, workspace);
    }
}

/// Its files were changed elsewhere (eg renamed in the project manager), so its next save writes
pub fn forget_written(id: ProjectId) {
    WRITTEN
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&id);
}

fn write_to(store: &ProjectStore, id: ProjectId, meta: ProjectMeta, workspace: SavedTree) {
    let mut written = WRITTEN.lock().unwrap_or_else(PoisonError::into_inner);
    if (written.get(&id)).is_some_and(|(last_meta, last)| *last_meta == meta && *last == workspace)
    {
        return;
    }
    let result = store
        .save_meta(id, &meta)
        .and_then(|()| store.save_workspace(id, &workspace));
    match result {
        Ok(()) => {
            written.insert(id, (meta, workspace));
        }
        Err(err) => log::warn!("Couldn't save project {id}: {err}"),
    }
}

/// The root project's work space is the world (the root's tree); its links' projects are saved too
pub fn save_root(store: &ProjectStore, mut world: SavedTree) {
    flush_tree_with(&mut world, &mut |id, meta, workspace| {
        write_to(store, id, meta, workspace);
    });
    let meta = store
        .load_meta(ProjectId::ROOT)
        .unwrap_or_else(|| ProjectMeta {
            name: ROOT_NAME.to_string(),
            ..ProjectMeta::default()
        });
    write_to(store, ProjectId::ROOT, meta, world);
}

/// The world saved by `save_root`, ready to restore
pub fn load_root(store: &ProjectStore) -> Option<SavedTree> {
    let mut world = store.load_workspace(ProjectId::ROOT)?;
    mark_ancestors(&mut world, &[ProjectId::ROOT]);
    Some(world)
}

/// Before restoring a work space inside `ancestors` (innermost first): its links to them become broken links,
/// the others learn them (args after the id), through groups but not other links
pub fn mark_ancestors(tree: &mut SavedTree, ancestors: &[ProjectId]) {
    if let Some(main) = &mut tree.main {
        match target(main) {
            Some(id) if ancestors.contains(&id) => *main = broken(),
            Some(_) => {
                if let SavedApplet::Spawner { args, .. } = main {
                    args.truncate(1);
                    args.extend(ancestors.iter().map(ToString::to_string));
                }
            }
            None => {
                if let SavedApplet::Spawner {
                    inner: Some(inner), ..
                } = main
                {
                    mark_ancestors(inner, ancestors);
                }
            }
        }
    }
    for child in &mut tree.children {
        mark_ancestors(child, ancestors);
    }
}

fn broken() -> SavedApplet {
    SavedApplet::Spawner {
        name: BROKEN_SPAWNER.to_string(),
        args: Vec::new(),
        inner: None,
    }
}

/// A link to the project, loading it (from `inner` if given, else the store) unless it is.
/// Args after its id: the projects it is in (`mark_ancestors`), so a link to one of them is broken instead.
fn load(args: &[&str], inner: Option<SavedTree>) -> Option<NodularAppletInitializer> {
    let mut ids = args.iter().map(|id| id.parse::<ProjectId>().ok());
    let id = ids.next()??;
    let ancestors: Vec<ProjectId> = ids.flatten().collect();
    // the root project's work space is the world, which everything is in
    if id == ProjectId::ROOT || ancestors.contains(&id) {
        return Some(broken_initializer());
    }
    let work_space = move || {
        let mut contents = inner.or_else(|| load_contents(id))?;
        let within: Vec<ProjectId> = std::iter::once(id).chain(ancestors).collect();
        mark_ancestors(&mut contents, &within);
        Some(GroupApplet::project(id, contents))
    };
    Some(LinkView::initializer(id, work_space))
}

/// The project the node is in: the nearest one up through the worlds (the root's world is the root project's)
pub fn project_of(uid: NodeUid) -> ProjectId {
    let worlds = worlds();
    let mut uid = uid;
    let mut seen = HashSet::new();
    while seen.insert(uid) {
        let parent = (worlds.node_world.get(&uid)).and_then(|world| worlds.parents.get(world));
        match parent {
            Some(WorldParent::Node(holder)) => uid = *holder,
            Some(WorldParent::Project(id)) => return *id,
            None => break,
        }
    }
    ProjectId::ROOT
}

/// A new project under `parent` (the root if it's gone) for a group with the look `look` (its label, directory,
/// icon, color) to become (#186, `adopt`)
pub fn create_for_group(parent: ProjectId, look: &SavedTree) -> Result<ProjectId, String> {
    let store = store().ok_or("No project store")?;
    let meta = ProjectMeta {
        name: look.label.clone().unwrap_or_default(),
        directory: look.directory.clone(),
        icon: look.icon.clone(),
        color: look.color,
    };
    let mut tree = store.load_tree();
    let parent = if tree.find(parent).is_some() {
        parent
    } else {
        ProjectId::ROOT
    };
    store
        .create(&mut tree, parent, &meta)
        .map_err(|err| format!("Couldn't make a project: {err}"))
}

/// A link to the new project `id`, whose work space is a group's live `contents` with its look, to replace the group
pub fn adopt(id: ProjectId, contents: DetachedTree, look: SavedTree) -> NodularAppletInitializer {
    LinkView::initializer(id, move || {
        Some(GroupApplet::adopted_project(id, contents, look))
    })
}

/// The project's work space in the store, its look on its root
fn load_contents(id: ProjectId) -> Option<SavedTree> {
    let store = store()?;
    let meta = store.load_meta(id)?;
    Some(SavedTree {
        label: Some(meta.name),
        directory: meta.directory,
        icon: meta.icon,
        color: meta.color,
        ..store.load_workspace(id).unwrap_or_default()
    })
}

/// In place of a link that would be in its own project
pub fn broken_initializer() -> NodularAppletInitializer {
    session::placeholder(broken(), BROKEN_LABEL.to_string())
}

/// A new link to the project (placed by the project manager)
pub fn link(id: ProjectId) -> Option<NodularAppletInitializer> {
    load(&[&id.to_string()], None)
}

/// Lets saved links (and broken ones) be made again
pub fn register(registry: &mut BTreeMap<String, AppletSpawner>) {
    registry.insert(SPAWNER.to_string(), spawner());
    registry.insert(BROKEN_SPAWNER.to_string(), broken_spawner());
}

fn spawner() -> AppletSpawner {
    struct Spawner;
    impl AppletSpawnerTrait for Spawner {
        fn create_initializer(&self, args: &[&str]) -> Option<NodularAppletInitializer> {
            load(args, None)
        }

        fn restore_initializer(
            &self,
            args: &[&str],
            inner: SavedTree,
        ) -> Option<NodularAppletInitializer> {
            load(args, Some(inner))
        }

        fn duplicate(&self) -> AppletSpawner {
            Box::new(Self)
        }
    }
    Box::new(Spawner)
}

fn broken_spawner() -> AppletSpawner {
    struct Spawner;
    impl AppletSpawnerTrait for Spawner {
        fn create_initializer(&self, _args: &[&str]) -> Option<NodularAppletInitializer> {
            Some(broken_initializer())
        }

        fn duplicate(&self) -> AppletSpawner {
            Box::new(Self)
        }
    }
    Box::new(Spawner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nodular_applet::group_applet::GroupApplet;

    fn id(n: u64) -> ProjectId {
        format!("{n:016x}").parse().unwrap()
    }

    fn link(n: u64, inner: Option<SavedTree>) -> SavedTree {
        SavedTree {
            main: Some(saved(id(n), inner)),
            ..SavedTree::default()
        }
    }

    fn group(children: Vec<SavedTree>) -> SavedTree {
        SavedTree {
            main: Some(session::saved_with_inner(
                GroupApplet::SPAWNER,
                Vec::new(),
                SavedTree {
                    children,
                    ..SavedTree::default()
                },
            )),
            ..SavedTree::default()
        }
    }

    fn args(tree: &SavedTree) -> Vec<String> {
        match &tree.main {
            Some(SavedApplet::Spawner { name, args, .. }) => {
                std::iter::once(name.clone()).chain(args.clone()).collect()
            }
            _ => Vec::new(),
        }
    }

    /// Links inside links, also in a group, go to the store and leave just the link
    #[test]
    fn flush_writes_nested_links() {
        let inner = SavedTree {
            label: Some("b".into()),
            children: vec![link(2, Some(SavedTree::default()))],
            ..SavedTree::default()
        };
        let mut tree = SavedTree {
            children: vec![group(vec![link(1, Some(inner))])],
            ..SavedTree::default()
        };
        let mut written = Vec::new();
        flush_tree_with(&mut tree, &mut |id, meta, workspace| {
            written.push((id.to_string(), meta.name, workspace.children.len()));
        });
        assert_eq!(
            written,
            [
                ("0000000000000002".to_string(), String::new(), 0),
                ("0000000000000001".to_string(), "b".to_string(), 1),
            ]
        );
        let mut expected = SavedTree {
            children: vec![group(vec![link(1, None)])],
            ..SavedTree::default()
        };
        assert_eq!(tree, expected);
        flush_tree_with(&mut expected, &mut |_, _, _| {
            panic!("nothing left to write")
        });
    }

    /// Links to the projects a work space is in break; others learn them
    #[test]
    fn links_to_ancestors_break() {
        let mut tree = SavedTree {
            children: vec![link(1, None), group(vec![link(2, None)]), link(3, None)],
            ..SavedTree::default()
        };
        let [one, two] = [id(1), id(2)];
        mark_ancestors(&mut tree, &[two, one]);
        assert_eq!(args(&tree.children[0]), ["broken_link"]);
        let SavedApplet::Spawner {
            inner: Some(inner), ..
        } = tree.children[1].main.as_ref().unwrap()
        else {
            panic!()
        };
        assert_eq!(args(&inner.children[0]), ["broken_link"]);
        assert_eq!(
            args(&tree.children[2]),
            [
                "link",
                "0000000000000003",
                &two.to_string(),
                &one.to_string()
            ]
        );
    }

    /// A node is in a project's work space through worlds, groups' nodes and other projects' links
    #[test]
    fn inside_follows_worlds_and_links() {
        let [x, y] = [id(0x101), id(0x102)];
        let [root_world, x_world, group_world, y_world] = [9001, 9002, 9003, 9004];
        let [group, link_x, link_y, link_back] = [(); 4].map(|()| NodeUid::new());
        set_world_parent(root_world, WorldParent::Project(ProjectId::ROOT));
        set_world_parent(x_world, WorldParent::Project(x));
        set_world_parent(group_world, WorldParent::Node(group));
        set_world_parent(y_world, WorldParent::Project(y));
        // the world links to x; x has a group holding a link to y
        enter_world(link_x, root_world);
        set_link(link_x, Some(x));
        enter_world(group, x_world);
        enter_world(link_y, group_world);
        set_link(link_y, Some(y));
        assert!(!inside(link_x, x));
        assert!(!inside(link_y, y));
        assert!(inside(link_y, x));
        // y links back to x: that link is in x, through y's link in x
        enter_world(link_back, y_world);
        set_link(link_back, Some(x));
        assert!(inside(link_back, x));
    }
    /// Worlds held by each other's nodes (never entered that way, but nothing here depends on it) end the search
    #[test]
    fn inside_ends_on_a_cycle() {
        let [a, b] = [(); 2].map(|()| NodeUid::new());
        let [a_world, b_world] = [9101, 9102];
        set_world_parent(a_world, WorldParent::Node(b));
        set_world_parent(b_world, WorldParent::Node(a));
        enter_world(a, a_world);
        enter_world(b, b_world);
        assert!(!inside(a, id(0x201)));
    }
}
