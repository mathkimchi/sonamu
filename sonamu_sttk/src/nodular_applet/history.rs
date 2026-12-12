//! Closed nodes, to restore (#162, see `.claude/SESSIONS.md`)

use crate::session;
use serde::{Deserialize, Serialize};
use sonamu_common::{
    command::NodeUid,
    sap::session::SavedTree,
    settings::{self, HistoryMode},
};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// How long after Close with children its nodes' closes still join its group;
/// a node that refused (eg a wl client) and closes later is on its own
const GROUP_TIME: Duration = Duration::from_secs(2);

/// A closed node, to restore
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Closed {
    /// Unique among entries (set by `record`)
    pub id: u64,
    /// The node without its children; its `id` is its uid, kept on restore
    pub tree: SavedTree,
    /// Parent first, up to the root, across worlds (`complete_ancestors`)
    pub ancestors: Vec<NodeUid>,
    /// The sibling before it; `None`: it was the first child
    pub prev: Option<NodeUid>,
    /// Its children, which its parent adopted
    pub children: Vec<NodeUid>,
    /// A dissolved group's contents (its inner root's children), to wrap back in
    #[serde(default)]
    pub contents: Vec<NodeUid>,
    /// Closed together (Close with children); restored together
    #[serde(default)]
    pub group: Option<u64>,
}

struct History {
    /// Newest last
    entries: Vec<Closed>,
    /// Being restored: taken by the world of the node it goes under
    pending: BTreeMap<u64, Closed>,
    next_id: u64,
    /// Nodes about to be closed together to their group and when it was made (not saved)
    grouping: BTreeMap<NodeUid, (u64, Instant)>,
    /// Since it was last saved
    changed: bool,
    /// Bumped on every change (`revision`)
    revision: u64,
}
impl History {
    /// The group the node's close joins, unless it was made too long ago
    fn take_group(&mut self, uid: NodeUid) -> Option<u64> {
        self.grouping
            .remove(&uid)
            .filter(|&(_, made)| made.elapsed() < GROUP_TIME)
            .map(|(group, _)| group)
    }

    fn touch(&mut self) {
        self.changed = true;
        self.revision += 1;
    }
}

static HISTORY: Mutex<History> = Mutex::new(History {
    entries: Vec::new(),
    pending: BTreeMap::new(),
    next_id: 1,
    grouping: BTreeMap::new(),
    changed: false,
    revision: 0,
});

fn history() -> MutexGuard<'static, History> {
    HISTORY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Makes the closes of these nodes one group
pub fn group(uids: impl IntoIterator<Item = NodeUid>) {
    let mut history = history();
    let group = history.next_id;
    history.next_id += 1;
    let now = Instant::now();
    history
        .grouping
        .retain(|_, &mut (_, made)| now - made < GROUP_TIME);
    history
        .grouping
        .extend(uids.into_iter().map(|uid| (uid, (group, now))));
}

/// Remembers the closed node, unless the mode is `none`; the oldest go past `limit`
pub fn record(mut closed: Closed) {
    let settings = settings::get().history.clone();
    if settings.mode == HistoryMode::None {
        return;
    }
    let mut history = history();
    closed.group = closed.tree.id.and_then(|uid| history.take_group(uid));
    closed.id = history.next_id;
    history.next_id += 1;
    history.entries.push(closed);
    let excess = history.entries.len().saturating_sub(settings.limit);
    history.entries.drain(..excess);
    history.touch();
}

/// The newest entry and the rest of its group, removed; newest first (the order to restore in)
pub fn pop_newest() -> Vec<Closed> {
    let mut history = history();
    let newest = take_newest(&mut history.entries);
    if !newest.is_empty() {
        history.touch();
    }
    newest
}

fn take_newest(entries: &mut Vec<Closed>) -> Vec<Closed> {
    entries
        .len()
        .checked_sub(1)
        .map_or_else(Vec::new, |newest| take_at(entries, newest))
}

/// The entry at `index` and the rest of its group, removed; newest first
fn take_at(entries: &mut Vec<Closed>, index: usize) -> Vec<Closed> {
    let Some(group) = entries[index].group else {
        return vec![entries.remove(index)];
    };
    let (mut same, rest): (Vec<_>, Vec<_>) = std::mem::take(entries)
        .into_iter()
        .partition(|entry| entry.group == Some(group));
    *entries = rest;
    same.reverse();
    same
}

/// The entry `id` and the rest of its group, removed; newest first (the order to restore in)
pub fn take(id: u64) -> Vec<Closed> {
    let mut history = history();
    let Some(index) = history.entries.iter().position(|entry| entry.id == id) else {
        return Vec::new();
    };
    history.touch();
    take_at(&mut history.entries, index)
}

/// Forgets the entry `id` and the rest of its group
pub fn remove(id: u64) {
    drop(take(id));
}

/// Forgets every entry
pub fn clear() {
    let mut history = history();
    history.entries.clear();
    history.touch();
}

/// Holds a popped entry until its world `take`s it
pub fn hold(entry: Closed) {
    history().pending.insert(entry.id, entry);
}

/// A held entry
pub fn take_pending(id: u64) -> Option<Closed> {
    history().pending.remove(&id)
}

/// Changes with every change of the entries, to tell when to redraw
pub fn revision() -> u64 {
    history().revision
}

pub fn entries() -> Vec<Closed> {
    history().entries.clone()
}

/// Extends the ancestors that stop at a world's root (eg a group's inner root) with those above it, up to `root`
/// (the root tree's), found in the root tree's saved form. Ones not found there (closed since) go straight to `root`.
pub fn complete_ancestors(root: NodeUid, tree: impl FnOnce() -> SavedTree) {
    let mut history = history();
    // where an entry's ancestors stop, if not at the root yet
    let open = |entry: &Closed| entry.ancestors.last().copied().filter(|&last| last != root);
    if !history.entries.iter().any(|entry| open(entry).is_some()) {
        return;
    }
    let tree = tree();
    for entry in &mut history.entries {
        let Some(last) = open(entry) else {
            continue;
        };
        let mut above = uid_ancestors(&tree, last).unwrap_or_default();
        if above.last() != Some(&root) {
            above.push(root);
        }
        entry.ancestors.extend(above);
    }
    history.touch();
}

/// The uids above `uid`, nearest first, through applets' inner trees too; `None` if it isn't in the tree
fn uid_ancestors(tree: &SavedTree, uid: NodeUid) -> Option<Vec<NodeUid>> {
    if tree.id == Some(uid) {
        return Some(Vec::new());
    }
    let inner = match &tree.main {
        Some(sonamu_common::sap::session::SavedApplet::Spawner {
            inner: Some(inner), ..
        }) => Some(&**inner),
        _ => None,
    };
    inner.into_iter().chain(&tree.children).find_map(|child| {
        let mut above = uid_ancestors(child, uid)?;
        above.extend(tree.id);
        Some(above)
    })
}

/// `history.json` beside the session (`None`: no session file)
fn path() -> Option<PathBuf> {
    Some(session::session_path()?.with_file_name("history.json"))
}

/// Loads the file (`path`) if the mode is `full`, reserving the ids in it. One that can't be read is moved aside (`.bad`).
pub fn load() {
    if settings::get().history.mode != HistoryMode::Full {
        return;
    }
    let Some(entries) = path().and_then(|path| session::load_json::<Vec<Closed>>(&path)) else {
        return;
    };
    let mut history = history();
    // a group's id is below its entries'
    let used = entries.iter().map(|entry| entry.id).max().unwrap_or(0);
    history.next_id = history.next_id.max(used + 1);
    history.entries = entries;
    history.changed = false;
    history.revision += 1;
}

/// Writes the file (`path`) if the mode is `full` and the history changed, atomically (through a temporary file)
pub fn save() {
    let Some(path) = path() else {
        return;
    };
    if settings::get().history.mode != HistoryMode::Full {
        return;
    }
    let mut history = history();
    if !history.changed {
        return;
    }
    match session::write_json(&path, &history.entries) {
        Ok(()) => history.changed = false,
        Err(err) => log::warn!("Couldn't save the history to {}: {err}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nodular_applet::group_applet::GroupApplet;
    use sonamu_common::sap::session::SavedApplet;

    fn node(id: NodeUid, main: Option<SavedApplet>, children: Vec<SavedTree>) -> SavedTree {
        SavedTree {
            id: Some(id),
            main,
            children,
            ..SavedTree::default()
        }
    }

    /// Ancestors go through a spawner's inner tree too, nearest first
    #[test]
    fn uid_ancestors_goes_through_inner() {
        let [root, group, inner_root, leaf, other] = [(); 5].map(|()| NodeUid::new());
        let inner = node(inner_root, None, vec![node(leaf, None, Vec::new())]);
        let spawner = SavedApplet::Spawner {
            name: GroupApplet::SPAWNER.to_string(),
            args: Vec::new(),
            inner: Some(Box::new(inner)),
        };
        let tree = node(root, None, vec![node(group, Some(spawner), Vec::new())]);
        assert_eq!(uid_ancestors(&tree, root), Some(Vec::new()));
        assert_eq!(
            uid_ancestors(&tree, leaf),
            Some(vec![inner_root, group, root])
        );
        assert_eq!(uid_ancestors(&tree, other), None);
    }

    fn entry(id: u64, group: Option<u64>) -> Closed {
        Closed {
            id,
            tree: SavedTree::default(),
            ancestors: Vec::new(),
            prev: None,
            children: Vec::new(),
            contents: Vec::new(),
            group,
        }
    }

    /// A group comes out together, newest first; others stay
    #[test]
    fn take_newest_takes_the_group() {
        let mut entries = vec![
            entry(1, Some(9)),
            entry(2, None),
            entry(3, Some(9)),
            entry(4, Some(9)),
        ];
        let ids = |entries: &[Closed]| entries.iter().map(|entry| entry.id).collect::<Vec<_>>();
        assert_eq!(ids(&take_newest(&mut entries)), [4, 3, 1]);
        assert_eq!(ids(&entries), [2]);
        assert_eq!(ids(&take_newest(&mut entries)), [2]);
        assert!(take_newest(&mut entries).is_empty());
    }

    /// An older entry is taken with its group, newest first; others keep their order
    #[test]
    fn take_at_takes_an_older_group() {
        let mut entries = vec![
            entry(1, Some(9)),
            entry(2, None),
            entry(3, Some(9)),
            entry(4, Some(7)),
            entry(5, None),
        ];
        let ids = |entries: &[Closed]| entries.iter().map(|entry| entry.id).collect::<Vec<_>>();
        assert_eq!(ids(&take_at(&mut entries, 0)), [3, 1]);
        assert_eq!(ids(&entries), [2, 4, 5]);
        assert_eq!(ids(&take_at(&mut entries, 1)), [4]);
        assert_eq!(ids(&entries), [2, 5]);
    }

    /// A close joins a fresh group once; a refused one closing later is on its own
    #[test]
    fn take_group_ignores_old_groups() {
        let [fresh, old] = [(); 2].map(|()| NodeUid::new());
        let now = Instant::now();
        let mut history = History {
            entries: Vec::new(),
            pending: BTreeMap::new(),
            next_id: 1,
            grouping: BTreeMap::from([
                (fresh, (1, now)),
                (old, (2, now.checked_sub(GROUP_TIME * 2).unwrap())),
            ]),
            changed: false,
            revision: 0,
        };
        assert_eq!(history.take_group(fresh), Some(1));
        assert_eq!(history.take_group(fresh), None);
        assert_eq!(history.take_group(old), None);
    }
}
