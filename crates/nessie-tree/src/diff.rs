//! Comparing two trees: what turns one into the other.

use crate::Error;
use content_addressable::ContentId;
use content_addressable::store::{NodeStore, NodeStoreExt as _};
use content_addressable::structures::dir_tree::{DirNode, Link};
use nessie_repo::RepoPath;
use std::collections::BTreeMap;

/// The most steps [`diff`] takes: directories read and changes found.
///
/// A tree can name one directory many times, so a few small nodes can describe
/// more files than any disk holds. Whoever sent the tree must not be able to
/// make the server list them.
const MAX_STEPS: usize = 2_000_000;

/// How deep [`diff`] follows directories. A file under more than this many
/// cannot be sent to a server.
pub const MAX_DEPTH: usize = 200;

/// The changes that turn the tree `from` into the tree `to`, in the form
/// [`apply`](crate::apply) takes: a link for each path that differs, or `None`
/// where nothing is left. A file that gave way to a directory is one removal
/// and a change for each file in the directory, and the other way around.
/// Removals come first, so the changes can also be made one after another.
///
/// Parts the two trees share are not read, so the cost grows with what differs.
/// An empty directory is not a change, because a volume holds none.
///
/// # Errors
///
/// [`Error::Node`] if a node is missing, [`Error::NotADirectory`] if a root
/// names a single file, [`Error::Repo`] for a name no volume can hold, and
/// [`Error::TooLarge`] if the trees are too deep or differ in too much.
pub fn diff<S: NodeStore + ?Sized>(
    store: &S,
    from: &ContentId,
    to: &ContentId,
) -> Result<Vec<(RepoPath, Option<Link>)>, Error> {
    let mut walk = Walk {
        store,
        steps: 0,
        gone: Vec::new(),
        here: Vec::new(),
    };
    if from != to {
        let (from, to) = (walk.top(from)?, walk.top(to)?);
        walk.directory(&RepoPath::root(), Some(&from), Some(&to), 0)?;
    }
    let gone = walk.gone.into_iter().map(|path| (path, None));
    let here = walk.here.into_iter().map(|(path, link)| (path, Some(link)));
    Ok(gone.chain(here).collect())
}

struct Walk<'a, S: ?Sized> {
    store: &'a S,
    steps: usize,
    gone: Vec<RepoPath>,
    here: Vec<(RepoPath, Link)>,
}

impl<S: NodeStore + ?Sized> Walk<'_, S> {
    fn top(&self, root: &ContentId) -> Result<ContentId, Error> {
        match self.store.get_node(root)? {
            Link::Dir { id } => Ok(id),
            _ => Err(Error::NotADirectory(root.to_string())),
        }
    }

    fn step(&mut self) -> Result<(), Error> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return Err(Error::TooLarge);
        }
        Ok(())
    }

    fn entries(&mut self, id: Option<&ContentId>) -> Result<BTreeMap<String, Link>, Error> {
        let Some(id) = id else {
            return Ok(BTreeMap::new());
        };
        self.step()?;
        Ok(self.store.get_node::<DirNode>(id)?.entries().clone())
    }

    /// Compare one directory with another. `None` is no directory.
    fn directory(
        &mut self,
        at: &RepoPath,
        from: Option<&ContentId>,
        to: Option<&ContentId>,
        depth: usize,
    ) -> Result<(), Error> {
        if depth > MAX_DEPTH {
            return Err(Error::TooLarge);
        }
        let mut old = self.entries(from)?;
        let new = self.entries(to)?;
        for (name, link) in new {
            let was = old.remove(&name);
            if was.as_ref() != Some(&link) {
                self.entry(&at.join(&name)?, was, Some(link), depth)?;
            }
        }
        for (name, was) in old {
            self.entry(&at.join(&name)?, Some(was), None, depth)?;
        }
        Ok(())
    }

    /// Compare what two trees hold under one name.
    fn entry(
        &mut self,
        path: &RepoPath,
        was: Option<Link>,
        now: Option<Link>,
        depth: usize,
    ) -> Result<(), Error> {
        self.step()?;
        let inside = |link: &Option<Link>| match link {
            Some(Link::Dir { id }) => Some(*id),
            _ => None,
        };
        let (old, new) = (inside(&was), inside(&now));
        if old.is_some() || new.is_some() {
            self.directory(path, old.as_ref(), new.as_ref(), depth + 1)?;
        }
        match now {
            Some(link) if new.is_none() => self.here.push((path.clone(), link)),
            _ if was.is_some() && old.is_none() => self.gone.push(path.clone()),
            _ => {}
        }
        Ok(())
    }
}
