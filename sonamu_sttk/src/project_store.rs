//! Projects on disk, one folder each (#112, see `.claude/SESSIONS.md`)

use crate::session::{load_json, write_json};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sonamu_common::sap::session::SavedTree;
use std::{
    collections::BTreeSet,
    fmt, fs,
    hash::{BuildHasher, RandomState},
    io,
    path::PathBuf,
    str::FromStr,
    time::SystemTime,
};

/// `$SONAMU_PROJECTS` (set but empty: none), else `$XDG_DATA_HOME/sonamu/projects` (`~/.local/share` by default)
pub fn projects_path() -> Option<PathBuf> {
    // tests never touch the real store
    if cfg!(test) {
        return Some(
            std::env::temp_dir().join(format!("sonamu-test-projects-{}", std::process::id())),
        );
    }
    if let Some(path) = std::env::var_os("SONAMU_PROJECTS") {
        return (!path.is_empty()).then(|| path.into());
    }
    Some(crate::session::xdg_dir("XDG_DATA_HOME", ".local/share")?.join("sonamu/projects"))
}

/// Random, written as 16 lowercase hex digits (also its folder's name)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ProjectId(u64);
impl ProjectId {
    /// Reserved for the root project
    pub const ROOT: Self = Self(0);

    fn random() -> Self {
        Self(RandomState::new().hash_one(SystemTime::now()))
    }
}
impl fmt::Display for ProjectId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}
impl FromStr for ProjectId {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        let hex = text.len() == 16 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        hex.then(|| u64::from_str_radix(text, 16).ok())
            .flatten()
            .map(Self)
            .ok_or(())
    }
}
impl Serialize for ProjectId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for ProjectId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse()
            .map_err(|()| serde::de::Error::custom(format!("not a project id: {text}")))
    }
}

/// Where a moved project goes, from another (`ProjectTree::move_to`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// As its last sub-project
    Inside,
    Before,
    After,
}

/// `tree.json`: the projects' hierarchy, the only place parents are kept; its root is `ProjectId::ROOT`, found
/// nowhere else, and no id is in it twice (`load_tree` makes it so, `create`/`move_to`/`trash` keep it)
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectTree {
    pub id: ProjectId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Self>,
}
impl ProjectTree {
    /// Takes the project out (`None`: not under the root), with its children or (`keep_children`) leaving them in
    /// its place
    fn remove(&mut self, id: ProjectId, keep_children: bool) -> Option<Self> {
        let Some(index) = self.children.iter().position(|child| child.id == id) else {
            return self
                .children
                .iter_mut()
                .find_map(|child| child.remove(id, keep_children));
        };
        let removed = self.children.remove(index);
        if keep_children {
            self.children
                .splice(index..index, removed.children.iter().cloned());
        }
        Some(removed)
    }

    /// Moves the project (with its sub-projects) next to or into `to`; false if it can't go there (its own subtree,
    /// the root, or either isn't found)
    pub fn move_to(&mut self, id: ProjectId, to: ProjectId, place: Place) -> bool {
        let into_itself = self.find(id).is_none_or(|moved| moved.find(to).is_some());
        let target_parent = match place {
            Place::Inside => Some(to),
            Place::Before | Place::After => self.parent_of(to).map(|parent| parent.id),
        };
        if into_itself || id == ProjectId::ROOT || self.find(to).is_none() {
            return false;
        }
        let Some(parent) = target_parent else {
            return false;
        };
        let moved = self.remove(id, false).expect("found, and not the root");
        let parent = self
            .find_mut(parent)
            .expect("`to` or its parent, neither in what moved");
        let index = match place {
            Place::Inside => parent.children.len(),
            Place::Before | Place::After => {
                let index = parent.children.iter().position(|child| child.id == to);
                index.expect("`to` is its child") + usize::from(place == Place::After)
            }
        };
        parent.children.insert(index, moved);
        true
    }

    /// The project whose child `id` is
    pub fn parent_of(&self, id: ProjectId) -> Option<&Self> {
        if self.children.iter().any(|child| child.id == id) {
            return Some(self);
        }
        self.children.iter().find_map(|child| child.parent_of(id))
    }

    /// Ids under it, depth first
    pub fn descendants(&self) -> Vec<ProjectId> {
        self.children
            .iter()
            .flat_map(|child| std::iter::once(child.id).chain(child.descendants()))
            .collect()
    }

    pub fn find(&self, id: ProjectId) -> Option<&Self> {
        if self.id == id {
            return Some(self);
        }
        self.children.iter().find_map(|child| child.find(id))
    }

    pub fn find_mut(&mut self, id: ProjectId) -> Option<&mut Self> {
        if self.id == id {
            return Some(self);
        }
        self.children
            .iter_mut()
            .find_map(|child| child.find_mut(id))
    }
}

/// `<id>/project.json`: what `SavedTree::{label, directory, icon, color}` hold on a project's inner root
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectMeta {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<sonamu_ui::color::Color>,
}

/// `<id>/view.json`: how the project view (#190) shows the project
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ViewState {
    /// Its folded sections
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collapsed: Vec<sonamu_common::settings::ProjectViewSection>,
}

/// The projects folder (`projects_path`): `tree.json`, then `<id>/project.json` and `<id>/workspace.json` (its
/// `SavedTree`). Writes are atomic; unparsable files are moved aside (`.json.bad`).
pub struct ProjectStore {
    dir: PathBuf,
}
impl ProjectStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn folder(&self, id: ProjectId) -> PathBuf {
        self.dir.join(id.to_string())
    }

    fn tree_path(&self) -> PathBuf {
        self.dir.join("tree.json")
    }

    /// Ids without a folder are dropped (their children move up); folders not in it are adopted by the root.
    /// None: just the root.
    pub fn load_tree(&self) -> ProjectTree {
        let path = self.tree_path();
        let mut tree: ProjectTree = load_json(&path).unwrap_or_default();
        if tree.id != ProjectId::ROOT {
            log::warn!("{} has no root project", path.display());
            let _ = fs::rename(&path, path.with_extension("json.bad"));
            tree = ProjectTree::default();
        }
        let mut folders = self.folders();
        folders.remove(&ProjectId::ROOT);
        tree.children = keep_found(std::mem::take(&mut tree.children), &mut folders);
        tree.children
            .extend(folders.into_iter().map(|id| ProjectTree {
                id,
                children: Vec::new(),
            }));
        tree
    }

    pub fn save_tree(&self, tree: &ProjectTree) -> io::Result<()> {
        write_json(&self.tree_path(), tree)
    }

    pub fn load_meta(&self, id: ProjectId) -> Option<ProjectMeta> {
        load_json(&self.folder(id).join("project.json"))
    }

    pub fn save_meta(&self, id: ProjectId, meta: &ProjectMeta) -> io::Result<()> {
        write_json(&self.folder(id).join("project.json"), meta)
    }

    /// Its project view's state (#190), apart from `project.json`, which its work space rewrites
    pub fn load_view(&self, id: ProjectId) -> ViewState {
        load_json(&self.folder(id).join("view.json")).unwrap_or_default()
    }

    pub fn save_view(&self, id: ProjectId, view: &ViewState) -> io::Result<()> {
        write_json(&self.folder(id).join("view.json"), view)
    }

    pub fn load_workspace(&self, id: ProjectId) -> Option<SavedTree> {
        load_json(&self.folder(id).join("workspace.json"))
    }

    pub fn save_workspace(&self, id: ProjectId, workspace: &SavedTree) -> io::Result<()> {
        write_json(&self.folder(id).join("workspace.json"), workspace)
    }

    /// A new project (its folder and `project.json`) as `parent`'s last child; saves `tree`
    pub fn create(
        &self,
        tree: &mut ProjectTree,
        parent: ProjectId,
        meta: &ProjectMeta,
    ) -> io::Result<ProjectId> {
        let Some(parent) = tree.find_mut(parent) else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no such parent project",
            ));
        };
        fs::create_dir_all(&self.dir)?;
        let id = loop {
            let id = ProjectId::random();
            if id == ProjectId::ROOT {
                continue;
            }
            match fs::create_dir(self.folder(id)) {
                Ok(()) => break id,
                Err(err) if err.kind() != io::ErrorKind::AlreadyExists => return Err(err),
                Err(_) => {}
            }
        };
        self.save_meta(id, meta)?;
        parent.children.push(ProjectTree {
            id,
            children: Vec::new(),
        });
        self.save_tree(tree)?;
        Ok(id)
    }

    /// Moves a project's folder to `.trash/`, with its sub-projects' (`with_children`) or moving them up to its
    /// parent; saves `tree`
    pub fn trash(
        &self,
        tree: &mut ProjectTree,
        id: ProjectId,
        with_children: bool,
    ) -> io::Result<()> {
        let Some(removed) = tree.remove(id, !with_children) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no such project"));
        };
        let trash = self.dir.join(".trash");
        fs::create_dir_all(&trash)?;
        let mut ids = vec![id];
        if with_children {
            ids.extend(removed.descendants());
        }
        for id in ids {
            let to = trash.join(id.to_string());
            let _ = fs::remove_dir_all(&to);
            match fs::rename(self.folder(id), to) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
                _ => {}
            }
        }
        self.save_tree(tree)
    }

    /// Ids of the project folders
    fn folders(&self) -> BTreeSet<ProjectId> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return BTreeSet::new();
        };
        entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .collect()
    }
}

/// Keeps the nodes whose id is in `found` (taking it out, so a repeated id is dropped); others give way to their
/// children
fn keep_found(nodes: Vec<ProjectTree>, found: &mut BTreeSet<ProjectId>) -> Vec<ProjectTree> {
    nodes
        .into_iter()
        .flat_map(|mut node| {
            let kept = found.remove(&node.id);
            node.children = keep_found(std::mem::take(&mut node.children), found);
            if kept { vec![node] } else { node.children }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> ProjectStore {
        let dir =
            std::env::temp_dir().join(format!("sonamu-projects-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        ProjectStore::new(dir)
    }

    fn leaf(id: ProjectId) -> ProjectTree {
        ProjectTree {
            id,
            children: Vec::new(),
        }
    }

    #[test]
    fn ids_are_16_lowercase_hex_digits() {
        let id = ProjectId(0xab);
        assert_eq!(id.to_string(), "00000000000000ab");
        assert_eq!("00000000000000ab".parse(), Ok(id));
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"00000000000000ab\"");
        assert_eq!(
            serde_json::from_str::<ProjectId>("\"00000000000000ab\"").unwrap(),
            id
        );
        for bad in [
            "00000000000000AB",
            "ab",
            "+0000000000000ab",
            "0000000000000000ab",
        ] {
            assert!(bad.parse::<ProjectId>().is_err(), "{bad}");
        }
        assert_ne!(ProjectId::random(), ProjectId::random());
    }

    #[test]
    fn no_tree_is_just_the_root() {
        assert_eq!(store("empty").load_tree(), ProjectTree::default());
    }

    #[test]
    fn created_projects_reload() {
        let store = store("create");
        let mut tree = store.load_tree();
        let meta = ProjectMeta {
            name: "a".into(),
            directory: Some("/tmp".into()),
            icon: Some("x".into()),
            color: None,
        };
        let a = store.create(&mut tree, ProjectId::ROOT, &meta).unwrap();
        let b = store.create(&mut tree, a, &ProjectMeta::default()).unwrap();
        assert!(store.create(&mut tree, ProjectId(1), &meta).is_err());
        let workspace = SavedTree {
            label: Some("a".into()),
            ..Default::default()
        };
        store.save_workspace(a, &workspace).unwrap();

        let mut a_tree = leaf(a);
        a_tree.children.push(leaf(b));
        assert_eq!(tree.children, vec![a_tree]);
        assert_eq!(store.load_tree(), tree);
        assert_eq!(store.load_meta(a), Some(meta));
        assert_eq!(store.load_meta(b), Some(ProjectMeta::default()));
        assert_eq!(store.load_workspace(a), Some(workspace));
        assert_eq!(store.load_workspace(b), None);
    }

    #[test]
    fn orphans_are_adopted_and_missing_folders_dropped() {
        let store = store("repair");
        let (gone, kept, orphan) = (ProjectId(1), ProjectId(2), ProjectId(3));
        for id in [ProjectId::ROOT, kept, orphan] {
            store.save_meta(id, &ProjectMeta::default()).unwrap();
        }
        let mut gone_tree = leaf(gone);
        gone_tree.children.push(leaf(kept));
        let tree = ProjectTree {
            children: vec![gone_tree, leaf(kept)],
            ..Default::default()
        };
        store.save_tree(&tree).unwrap();

        let repaired = ProjectTree {
            children: vec![leaf(kept), leaf(orphan)],
            ..Default::default()
        };
        assert_eq!(store.load_tree(), repaired);
    }

    #[test]
    fn unparsable_files_are_moved_aside() {
        let store = store("bad");
        fs::create_dir_all(store.folder(ProjectId(1))).unwrap();
        fs::write(store.tree_path(), "{").unwrap();
        fs::write(store.folder(ProjectId(1)).join("project.json"), "{").unwrap();

        let mut tree = ProjectTree::default();
        tree.children.push(leaf(ProjectId(1)));
        assert_eq!(store.load_tree(), tree);
        assert!(store.dir.join("tree.json.bad").exists());
        assert_eq!(store.load_meta(ProjectId(1)), None);
        assert!(store.folder(ProjectId(1)).join("project.json.bad").exists());
    }

    /// Deleting moves the folder to the trash; its sub-projects move up, or go too
    #[test]
    fn trash_keeps_or_takes_sub_projects() {
        let store = store("trash");
        let mut tree = store.load_tree();
        let meta = ProjectMeta::default();
        let a = store.create(&mut tree, ProjectId::ROOT, &meta).unwrap();
        let b = store.create(&mut tree, a, &meta).unwrap();
        let c = store.create(&mut tree, b, &meta).unwrap();

        store.trash(&mut tree, a, false).unwrap();
        let mut b_tree = leaf(b);
        b_tree.children.push(leaf(c));
        assert_eq!(tree.children, vec![b_tree]);
        assert!(store.dir.join(".trash").join(a.to_string()).exists());
        assert_eq!(store.load_tree(), tree);

        store.trash(&mut tree, b, true).unwrap();
        assert_eq!(tree.children, Vec::new());
        assert!(!store.folder(c).exists());
        assert_eq!(store.load_tree(), tree);
        assert!(store.trash(&mut tree, b, true).is_err());
    }

    /// A move takes the subtree along, among siblings or into another; never into itself
    #[test]
    fn moves_keep_subtrees() {
        let [a, b, c, d] = [1, 2, 3, 4].map(ProjectId);
        let node = |id, children| ProjectTree { id, children };
        let mut tree = node(
            ProjectId::ROOT,
            vec![node(a, vec![leaf(b)]), leaf(c), leaf(d)],
        );
        let ids = |tree: &ProjectTree| {
            tree.children
                .iter()
                .map(|child| child.id)
                .collect::<Vec<_>>()
        };

        assert!(tree.move_to(a, d, Place::After));
        assert_eq!(ids(&tree), [c, d, a]);
        assert_eq!(ids(&tree.children[2]), [b]);
        assert!(tree.move_to(a, c, Place::Before));
        assert_eq!(ids(&tree), [a, c, d]);
        assert!(tree.move_to(d, b, Place::Inside));
        assert_eq!(ids(tree.find(b).unwrap()), [d]);
        assert!(tree.move_to(b, c, Place::Before));
        assert_eq!(ids(&tree), [a, b, c]);
        assert_eq!(ids(&tree.children[0]), []);

        let unchanged = tree.clone();
        assert!(!tree.move_to(b, d, Place::Inside));
        assert!(!tree.move_to(b, d, Place::After));
        assert!(!tree.move_to(b, b, Place::Before));
        assert!(!tree.move_to(ProjectId::ROOT, a, Place::Inside));
        assert!(!tree.move_to(a, ProjectId::ROOT, Place::Before));
        assert!(!tree.move_to(ProjectId(9), a, Place::Inside));
        assert_eq!(tree, unchanged);
    }
}
