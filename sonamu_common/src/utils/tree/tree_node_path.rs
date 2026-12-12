/// Child indices from a tree's root, like a file path
#[derive(Clone, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub struct TreeNodePath(pub Vec<usize>);
impl TreeNodePath {
    #[must_use]
    pub const fn new_root() -> Self {
        Self(Vec::new())
    }

    #[must_use]
    pub const fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// The root's is 0
    #[must_use]
    pub const fn depth(&self) -> usize {
        self.0.len()
    }

    /// The path after this one depth first (a node, then its children in order), if `tree` has one
    fn dfs_next(mut self, tree: &impl TraversableTree) -> Option<Self> {
        self.0.push(0);
        if tree.exists_at(&self) {
            return Some(self);
        }
        self.0.pop();
        // a leaf: the next sibling of it, else of its closest ancestor with one
        while let Some(index) = self.0.pop() {
            self.0.push(index + 1);
            if tree.exists_at(&self) {
                return Some(self);
            }
            self.0.pop();
        }
        None
    }
}
impl<T: Into<Vec<usize>>> From<T> for TreeNodePath {
    fn from(val: T) -> Self {
        Self(val.into())
    }
}

pub trait TraversableTree {
    fn exists_at(&self, path: &TreeNodePath) -> bool;

    /// Every node's path, depth first: a node, then its children in order (eg 1 { 2 { 3, 4 }, 5 { 6 } })
    fn iter_paths_dfs(&self) -> DfsPathsIterator<'_, Self>
    where
        Self: Sized,
    {
        DfsPathsIterator {
            tree: self,
            next_path: Some(TreeNodePath::new_root()),
        }
    }
}

pub struct DfsPathsIterator<'a, T: TraversableTree> {
    tree: &'a T,
    next_path: Option<TreeNodePath>,
}
impl<T: TraversableTree> Iterator for DfsPathsIterator<'_, T> {
    type Item = TreeNodePath;

    fn next(&mut self) -> Option<Self::Item> {
        let path = self.next_path.take()?;
        self.next_path = path.clone().dfs_next(self.tree);
        Some(path)
    }
}
