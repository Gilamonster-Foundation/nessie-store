//! Changing a tree: the new tree from the old one and what differs.

use crate::Error;
use content_addressable::ContentId;
use content_addressable::store::{NodeStore, NodeStoreExt as _};
use content_addressable::structures::dir_tree::{DirNode, Link};
use nessie_repo::RepoPath;
use std::collections::BTreeMap;

/// The root of the tree that `root` becomes once `changes` are made, with its
/// new nodes stored. Without a `root` the changes are made to an empty tree.
///
/// A change puts a link at a path, or with `None` takes away the file or link
/// there. Taking away what is not there is no error. Directories come and go
/// with what is in them, as in a volume, so a directory left empty is gone.
/// The order of the changes does not matter: a file that gives way to a
/// directory of the same name is one removal, and one change for each file in
/// the directory.
///
/// Only the directories above a change are read and written again.
//
// ponytail: a directory is one node, so one change in a directory of 60,000
// files writes a node of several megabytes. Split large nodes when the library
// gets a sharded directory.
///
/// # Errors
///
/// [`Error::Node`] if a node of the old tree is missing or a new one cannot be
/// stored, [`Error::NotADirectory`] if `root` names a single file.
pub fn apply<S: NodeStore + ?Sized>(
    store: &mut S,
    root: Option<&ContentId>,
    changes: &[(RepoPath, Option<Link>)],
) -> Result<ContentId, Error> {
    let top = match root.map(|root| store.get_node::<Link>(root)).transpose()? {
        None => None,
        Some(Link::Dir { id }) => Some(id),
        Some(_) => {
            return Err(Error::NotADirectory(
                root.map(ToString::to_string).unwrap_or_default(),
            ));
        }
    };
    let changes = changes
        .iter()
        .map(|(path, link)| (path.as_str(), link.as_ref()))
        .collect();
    let id = match directory(store, top, changes)? {
        Some(id) => id,
        None => store.put_node(&DirNode::new([])?)?,
    };
    Ok(store.put_node(&Link::Dir { id })?)
}

/// What changes at one name of a directory.
#[derive(Default)]
struct Here<'a> {
    /// A change to the name itself.
    itself: Option<Option<&'a Link>>,
    /// Changes inside the directory of that name.
    inside: Vec<(&'a str, Option<&'a Link>)>,
}

/// Change one directory. Returns its new id, or `None` if nothing is left in it.
fn directory<S: NodeStore + ?Sized>(
    store: &mut S,
    id: Option<ContentId>,
    changes: Vec<(&str, Option<&Link>)>,
) -> Result<Option<ContentId>, Error> {
    let mut entries = match id {
        Some(id) => store.get_node::<DirNode>(&id)?.entries().clone(),
        None => BTreeMap::new(),
    };
    let mut names: BTreeMap<&str, Here<'_>> = BTreeMap::new();
    for (path, link) in changes {
        match path.split_once('/') {
            Some((name, rest)) => names.entry(name).or_default().inside.push((rest, link)),
            None => names.entry(path).or_default().itself = Some(link),
        }
    }
    for (name, here) in names {
        let below = match entries.get(name) {
            Some(Link::Dir { id }) => Some(*id),
            _ => None,
        };
        if here.itself == Some(None) && below.is_none() {
            entries.remove(name);
        }
        if !here.inside.is_empty() {
            match directory(store, below, here.inside)? {
                Some(id) => drop(entries.insert(name.to_owned(), Link::Dir { id })),
                None if below.is_some() => drop(entries.remove(name)),
                None => {}
            }
        }
        if let Some(Some(link)) = here.itself {
            entries.insert(name.to_owned(), link.clone());
        }
    }
    if entries.is_empty() {
        return Ok(None);
    }
    Ok(Some(store.put_node(&DirNode::new(entries)?)?))
}
