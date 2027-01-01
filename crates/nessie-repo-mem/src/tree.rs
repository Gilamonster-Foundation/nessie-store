//! The in-memory tree: a flat, ordered map from path to what is there.
//!
//! Directories are not stored. A directory exists exactly when some stored
//! path lies under it, which is the rule the contract states for every
//! implementation.

use nessie_repo::{Delta, EntryKind, RepoError, RepoPath};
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
    /// A recorded conflict, with what each side held.
    Conflict(Arc<Sides>),
}

/// What one side of a conflict held at the path.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Held {
    Nothing,
    /// A directory, with what it held: each entry's path below the
    /// directory, and the file or link there.
    Dir(Arc<BTreeMap<String, Node>>),
    /// A file or a link, never a conflict.
    Leaf(Node),
}

impl Held {
    pub(crate) fn kind(&self) -> Option<EntryKind> {
        match self {
            Self::Nothing => None,
            Self::Dir(_) => Some(EntryKind::Dir),
            Self::Leaf(node) => Some(node.kind()),
        }
    }
}

/// The three sides of a recorded conflict.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Sides {
    pub(crate) base: Held,
    pub(crate) trunk: Held,
    pub(crate) incoming: Held,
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
            Self::Conflict(_) => EntryKind::Conflict,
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

/// The conflicts in the tree, in path order.
pub(crate) fn conflicts(tree: &Tree) -> impl Iterator<Item = (&RepoPath, &Sides)> {
    tree.iter().filter_map(|(path, node)| match node {
        Node::Conflict(sides) => Some((path, sides.as_ref())),
        _ => None,
    })
}

/// The bytes of the file at `path`.
pub(crate) fn file(tree: &Tree, path: &RepoPath) -> Result<Arc<[u8]>, RepoError> {
    match tree.get(path) {
        Some(Node::File { data, .. }) => Ok(Arc::clone(data)),
        Some(Node::Conflict(_)) => Err(RepoError::Conflicted(path.clone())),
        Some(Node::Symlink(_)) => Err(RepoError::NotAFile(path.clone())),
        None if is_dir(tree, path) => Err(RepoError::NotAFile(path.clone())),
        None => Err(RepoError::NotFound(path.clone())),
    }
}

/// The paths whose entries differ, in path order, with what `to` holds.
pub(crate) fn diff(from: &Tree, to: &Tree) -> Vec<Delta> {
    let paths: BTreeSet<_> = from.keys().chain(to.keys()).collect();
    paths
        .into_iter()
        .filter(|path| from.get(*path) != to.get(*path))
        .map(|path| Delta {
            path: path.clone(),
            now: to.get(path).map(Node::kind),
        })
        .collect()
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

/// A node as the sides it adds and the sides it takes away. A file or a link
/// adds itself. A conflict adds its trunk and incoming sides and takes away
/// its base.
fn terms(node: Option<&Node>) -> (Vec<Held>, Vec<Held>) {
    match node {
        Some(Node::Conflict(sides)) => (
            vec![sides.trunk.clone(), sides.incoming.clone()],
            vec![sides.base.clone()],
        ),
        Some(leaf) => (vec![Held::Leaf(leaf.clone())], Vec::new()),
        None => (vec![Held::Nothing], Vec::new()),
    }
}

/// What `onto + change - base` comes to at one path: `None` for nothing, a
/// file or a link where the sides cancel down to one, a conflict otherwise.
///
/// A side that is added and taken away cancels, so a conflict that is carried
/// onto a newer trunk keeps its base and its incoming side and takes the new
/// trunk's.
fn combine(was: Option<&Node>, theirs: Option<&Node>, ours: Option<&Node>) -> Option<Node> {
    let (mut adds, mut removes) = terms(theirs);
    let (ours_adds, ours_removes) = terms(ours);
    let (was_adds, was_removes) = terms(was);
    adds.extend(ours_adds);
    adds.extend(was_removes);
    removes.extend(ours_removes);
    removes.extend(was_adds);
    removes.retain(|gone| match adds.iter().rposition(|add| add == gone) {
        Some(found) => {
            adds.remove(found);
            false
        }
        None => true,
    });
    // Both sides making the same change is that change, not a conflict.
    if adds.iter().all(|add| *add == adds[0]) {
        adds.truncate(1);
        removes.clear();
    }
    match (adds.as_slice(), removes.first()) {
        ([Held::Leaf(node)], None) => Some(node.clone()),
        ([Held::Nothing | Held::Dir(_)], None) => None,
        // ponytail: more than three sides are recorded as the first and the
        // last added and the first taken away. No sequence of trait calls
        // makes one today. Keep every side when one does.
        ([trunk, .., incoming], Some(base)) => Some(Node::Conflict(Arc::new(Sides {
            base: base.clone(),
            trunk: trunk.clone(),
            incoming: incoming.clone(),
        }))),
        _ => None,
    }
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
            combine(was, theirs, ours)
        };
        match merged {
            Some(node) => out.insert(path.clone(), node),
            None => out.remove(path),
        };
    }
    settle_clashes(&mut out, [base, onto, change]);
    out
}

/// What `tree` holds at `path`, as one side of a conflict there.
fn held(tree: &Tree, path: &RepoPath) -> Held {
    match tree.get(path) {
        // The tree is the change being carried, so its own side is the one
        // that still stands.
        Some(Node::Conflict(sides)) => sides.incoming.clone(),
        Some(leaf) => Held::Leaf(leaf.clone()),
        None if is_dir(tree, path) => {
            let skip = path.as_str().len() + 1;
            // ponytail: a conflict inside a directory side is left out.
            // Keep it once conflicts can nest.
            let inside = under(tree, path)
                .into_iter()
                .filter(|(_, node)| !matches!(node, Node::Conflict(_)))
                .map(|(p, node)| (p.as_str()[skip..].to_owned(), node.clone()));
            Held::Dir(Arc::new(inside.collect()))
        }
        None => Held::Nothing,
    }
}

/// Make `path` hold what one side of a conflict held, in place of whatever
/// is there.
pub(crate) fn put(tree: &mut Tree, path: &RepoPath, held: &Held) -> Result<(), RepoError> {
    match remove(tree, path) {
        Ok(_) | Err(RepoError::NotFound(_)) => {}
        Err(other) => return Err(other),
    }
    match held {
        Held::Nothing => {}
        Held::Leaf(node) => place(tree, path.clone(), node.clone())?,
        Held::Dir(inside) => {
            for (below, node) in inside.iter() {
                let to = RepoPath::parse(&format!("{}/{below}", path.as_str()))?;
                place(tree, to, node.clone())?;
            }
        }
    }
    Ok(())
}

/// One side made `a` a file and the other put files under `a/`: keep the tree
/// well formed by recording a conflict at `a`, with the directory as a side.
///
/// The files under `a/` leave the merged view and stay inside the conflict,
/// on the side that had the directory.
fn settle_clashes(tree: &mut Tree, [base, onto, change]: [&Tree; 3]) {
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
        let sides = Sides {
            base: held(base, &path),
            trunk: held(onto, &path),
            incoming: held(change, &path),
        };
        tree.insert(path, Node::Conflict(Arc::new(sides)));
    }
}
