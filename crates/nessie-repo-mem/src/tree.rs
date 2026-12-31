//! The in-memory tree: a flat, ordered map from path to what is there.
//!
//! Directories are not stored. A directory exists exactly when some stored
//! path lies under it, which is the rule the contract states for every
//! implementation.

use nessie_repo::{EntryKind, RepoError, RepoPath};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

/// What one path holds.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Node {
    File {
        data: Arc<[u8]>,
        executable: bool,
    },
    Symlink(String),
    /// A recorded conflict. This implementation keeps no sides: the contract
    /// only asks that the path reads as conflicted until it is overwritten.
    Conflict,
}

impl Node {
    pub(crate) fn kind(&self) -> EntryKind {
        match self {
            Self::File { data, executable } => EntryKind::File {
                size: data.len() as u64,
                executable: *executable,
            },
            Self::Symlink(target) => EntryKind::Symlink {
                target: target.clone(),
            },
            Self::Conflict => EntryKind::Conflict,
        }
    }
}

pub(crate) type Tree = BTreeMap<RepoPath, Node>;

/// The stored entries strictly inside `dir`, in path order.
pub(crate) fn under<'a>(tree: &'a Tree, dir: &RepoPath) -> Vec<(&'a RepoPath, &'a Node)> {
    if dir.is_root() {
        return tree.iter().collect();
    }
    let prefix = format!("{}/", dir.as_str());
    tree.range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
        .take_while(|(path, _)| path.as_str().starts_with(&prefix))
        .collect()
}

/// Whether `path` is a directory: the root, or the parent of a stored entry.
pub(crate) fn is_dir(tree: &Tree, path: &RepoPath) -> bool {
    if path.is_root() {
        return true;
    }
    let prefix = format!("{}/", path.as_str());
    tree.range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
        .next()
        .is_some_and(|(found, _)| found.as_str().starts_with(&prefix))
}

/// What `path` holds, or `None` if nothing is there.
pub(crate) fn kind_at(tree: &Tree, path: &RepoPath) -> Option<EntryKind> {
    match tree.get(path) {
        Some(node) => Some(node.kind()),
        None => is_dir(tree, path).then_some(EntryKind::Dir),
    }
}

/// The paths that hold a conflict, in path order.
pub(crate) fn conflicts(tree: &Tree) -> impl Iterator<Item = &RepoPath> {
    tree.iter()
        .filter(|(_, node)| **node == Node::Conflict)
        .map(|(path, _)| path)
}

/// Refuse `path` if one of its parent directories is a stored entry.
fn check_parents(tree: &Tree, path: &RepoPath) -> Result<(), RepoError> {
    let mut parent = path.parent();
    while let Some(dir) = parent.filter(|dir| !dir.is_root()) {
        if tree.contains_key(&dir) {
            return Err(RepoError::NotADirectory(dir));
        }
        parent = dir.parent();
    }
    Ok(())
}

fn refuse_root(path: &RepoPath, verb: &str) -> Result<(), RepoError> {
    if path.is_root() {
        return Err(RepoError::InvalidPath(format!("the root cannot be {verb}")));
    }
    Ok(())
}

/// Create or replace the file, link or conflict at `path`.
pub(crate) fn place(tree: &mut Tree, path: RepoPath, node: Node) -> Result<(), RepoError> {
    refuse_root(&path, "written")?;
    check_parents(tree, &path)?;
    if is_dir(tree, &path) {
        return Err(RepoError::NotAFile(path));
    }
    tree.insert(path, node);
    Ok(())
}

/// Remove what is at `path`, a directory with everything under it, and return
/// what was removed.
pub(crate) fn remove(tree: &mut Tree, path: &RepoPath) -> Result<Vec<(RepoPath, Node)>, RepoError> {
    refuse_root(path, "removed")?;
    if let Some(node) = tree.remove(path) {
        return Ok(vec![(path.clone(), node)]);
    }
    let inside: Vec<RepoPath> = under(tree, path)
        .into_iter()
        .map(|(p, _)| p.clone())
        .collect();
    if inside.is_empty() {
        return Err(RepoError::NotFound(path.clone()));
    }
    Ok(inside
        .into_iter()
        .filter_map(|p| tree.remove(&p).map(|node| (p, node)))
        .collect())
}

/// Move what is at `from` to `to`, replacing a file or link already there.
pub(crate) fn rename(tree: &mut Tree, from: &RepoPath, to: &RepoPath) -> Result<(), RepoError> {
    refuse_root(from, "renamed")?;
    refuse_root(to, "renamed onto")?;
    if to != from && to.starts_with(from) {
        return Err(RepoError::InvalidPath(format!(
            "{from} cannot be moved into itself"
        )));
    }
    if kind_at(tree, from).is_none() {
        return Err(RepoError::NotFound(from.clone()));
    }
    if from == to {
        return Ok(());
    }
    check_parents(tree, to)?;
    if is_dir(tree, to) {
        return Err(RepoError::NotAFile(to.clone()));
    }
    if tree.contains_key(to) && !tree.contains_key(from) {
        return Err(RepoError::NotADirectory(to.clone()));
    }
    for (old, node) in remove(tree, from)? {
        let moved = format!("{}{}", to.as_str(), &old.as_str()[from.as_str().len()..]);
        tree.insert(RepoPath::parse(&moved)?, node);
    }
    Ok(())
}

/// Carry `change` from `base` onto `onto`: a three-way merge, one whole path at
/// a time. A path both sides changed differently becomes a conflict.
pub(crate) fn merge(base: &Tree, onto: &Tree, change: &Tree) -> Tree {
    let mut out = onto.clone();
    let touched: BTreeSet<&RepoPath> = base.keys().chain(change.keys()).collect();
    for path in touched {
        let (was, theirs, ours) = (base.get(path), onto.get(path), change.get(path));
        if ours == was {
            continue; // the change left this path alone
        }
        let merged = if theirs == was || theirs == ours {
            ours.cloned()
        } else {
            Some(Node::Conflict)
        };
        match merged {
            Some(node) => out.insert(path.clone(), node),
            None => out.remove(path),
        };
    }
    settle_clashes(&mut out);
    out
}

/// One side made `a` a file and the other put files under `a/`: keep the tree
/// well formed by recording a conflict at `a`.
///
/// ponytail: the files under `a/` are dropped from the merged view. A backend
/// that stores conflict sides keeps them inside the conflict instead.
fn settle_clashes(tree: &mut Tree) {
    let clashing: Vec<RepoPath> = tree
        .keys()
        .filter(|path| is_dir(tree, path))
        .cloned()
        .collect();
    for path in clashing {
        for inside in under(tree, &path)
            .into_iter()
            .map(|(p, _)| p.clone())
            .collect::<Vec<_>>()
        {
            tree.remove(&inside);
        }
        tree.insert(path, Node::Conflict);
    }
}
