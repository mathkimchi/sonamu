use super::tree_node_path::{TraversableTree, TreeNodePath};
use serde::{Deserialize, Serialize};
use std::ops::Index;

/// A value and its children, each a tree itself: it knows nothing above it, so every node is the root of its own
/// subtree, and every state is a valid tree
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone)]
pub struct RecursiveTreeNode<T> {
    value: T,
    children: Vec<Self>,
}
impl<T> RecursiveTreeNode<T> {
    pub const fn new(value: T, children: Vec<Self>) -> Self {
        Self { value, children }
    }

    pub const fn from_value(value: T) -> Self {
        Self::new(value, Vec::new())
    }

    /// Gets the value held by this node.
    /// If this is the root node, we can say this is the root value.
    pub const fn get_value(&self) -> &T {
        &self.value
    }

    pub const fn get_value_mut(&mut self) -> &mut T {
        &mut self.value
    }

    /// add child as last
    pub fn push_child_node(&mut self, child_node: Self) {
        self.children.push(child_node);
    }

    pub fn child(&self, index: usize) -> Option<&Self> {
        self.children.get(index)
    }

    pub fn safe_get(&self, path: &TreeNodePath) -> Option<&Self> {
        path.0
            .iter()
            .try_fold(self, |node, &index| node.child(index))
    }

    /// `focus`: the rest of the focus path from this node, if it goes through it
    fn append_to_string(
        &self,
        s: &mut String,
        value_stringizer: &impl Fn(&T) -> String,
        prefix: &str,
        focus: Option<&[usize]>,
    ) {
        match focus {
            Some([]) => s.push('>'),
            Some(_) => s.push('→'),
            None => {}
        }
        // value stringizer should return a single line
        s.push_str(&value_stringizer(self.get_value()));
        s.push('\n');

        let last = self.children.len().saturating_sub(1);
        for (index, child) in self.children.iter().enumerate() {
            let (branch, below) = if index == last {
                ('└', ' ')
            } else {
                ('├', '│')
            };
            s.push_str(prefix);
            s.push(branch);
            let focus = match focus {
                Some([first, rest @ ..]) if *first == index => Some(rest),
                _ => None,
            };
            child.append_to_string(s, value_stringizer, &format!("{prefix}{below}"), focus);
        }
    }

    /// The tree drawn with box characters, one node per line, the focus path marked. Uses the algorithm from:
    /// <https://andrewlock.net/creating-an-ascii-art-tree-in-csharp/>
    pub fn simple_to_string(
        &self,
        value_stringizer: &impl Fn(&T) -> String,
        focus_path: Option<&TreeNodePath>,
    ) -> String {
        let mut s = String::new();
        self.append_to_string(
            &mut s,
            value_stringizer,
            "",
            focus_path.map(|path| path.0.as_slice()),
        );
        s
    }
}
/// Panics if there's no node at the path (eg not one from `iter_paths_dfs`)
impl<T> Index<&TreeNodePath> for RecursiveTreeNode<T> {
    type Output = T;

    fn index(&self, path: &TreeNodePath) -> &Self::Output {
        &self.safe_get(path).expect("a path of this tree").value
    }
}
impl<T> TraversableTree for RecursiveTreeNode<T> {
    fn exists_at(&self, path: &TreeNodePath) -> bool {
        self.safe_get(path).is_some()
    }
}
