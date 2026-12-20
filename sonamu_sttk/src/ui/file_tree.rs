//! A directory as tree rows (the file manager's list, the project view's folder), alike everywhere

use super::tree_list::TreeRow;
use sonamu_common::settings;
use sonamu_ui::color::Color;
use std::{
    collections::HashSet,
    hash::BuildHasher,
    path::{Path, PathBuf},
};

/// A shown file or directory
pub struct Entry {
    pub path: PathBuf,
    pub depth: usize,
    pub is_dir: bool,
}

/// Directory names: the focused border's color, so they differ from files (`fg`) and open ones (`accent`)
#[must_use]
pub fn dir_text() -> Color {
    settings::get().border.focused
}

/// `dir`'s entries from `depth`, those in `expanded` with theirs after them: directories first, by name, hidden
/// ones left out
pub fn push_entries<S: BuildHasher>(
    dir: &Path,
    depth: usize,
    expanded: &HashSet<PathBuf, S>,
    entries: &mut Vec<Entry>,
) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<(bool, PathBuf)> = read_dir
        .filter_map(Result::ok)
        .filter(|child| !child.file_name().to_string_lossy().starts_with('.'))
        .map(|child| (child.path().is_dir(), child.path()))
        .collect();
    children.sort_by(|(a_dir, a), (b_dir, b)| b_dir.cmp(a_dir).then_with(|| a.cmp(b)));

    for (is_dir, path) in children {
        let expand = is_dir && expanded.contains(&path);
        entries.push(Entry {
            path: path.clone(),
            depth,
            is_dir,
        });
        if expand {
            push_entries(&path, depth + 1, expanded, entries);
        }
    }
}

/// Its row, `indent` levels further in: a directory with its expander, a file under directories' names in
/// `file_color`
pub fn row<Id, S: BuildHasher>(
    entry: &Entry,
    id: Id,
    indent: usize,
    expanded: &HashSet<PathBuf, S>,
    file_color: Color,
) -> TreeRow<Id> {
    let name = entry
        .path
        .file_name()
        .map_or_default(|name| name.to_string_lossy().into_owned());
    let (text, color, expander) = if entry.is_dir {
        (name, dir_text(), Some(!expanded.contains(&entry.path)))
    } else {
        (format!("  {name}"), file_color, None)
    };
    TreeRow {
        color: Some(color),
        expander,
        ..TreeRow::new(id, indent + entry.depth, text)
    }
}
