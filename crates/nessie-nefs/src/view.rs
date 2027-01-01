//! The trees of a copy as a [`Repo`], for a [`Mount`](nessie_workspace::Mount)
//! to show and to write into.
//!
//! There is one workspace, and its working copy is a tree in the local store.
//! Nothing here uses the network. A file whose content is not here says so with
//! [`absent`], and whoever asked can fetch it and ask again.

use crate::journal::Journal;
use content_addressable::ContentId;
use content_addressable::store::{NodeStoreExt as _, StoreError};
use content_addressable::structures::dir_tree::{DirNode, Link};
use nessie_backend_core::{BackendError, CasBackend as _, Digest, ReclaimableCas as _};
use nessie_repo::{
    ChangeId, CommitId, CommitInfo, CommitRef, Delta, Edit, Entry, EntryKind, LandOutcome,
    Operation, Pruned, Repo, RepoError, RepoPath, Side, Verdict, Workspace, WorkspaceId,
};
use nessie_tree::{Nodes, apply, diff, digest};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, ErrorKind, Read};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// How many directories are kept decoded. All of them are dropped at once when
/// there are more.
const DIRS: usize = 20_000;

pub(crate) struct View {
    pub(crate) journal: Journal,
    dirs: Mutex<HashMap<ContentId, Arc<DirNode>>>,
    /// When each content was last read or saved, in milliseconds since 1970.
    used: Mutex<HashMap<String, u64>>,
    /// Held for reading while contents are added that no tree names yet, and for
    /// writing while those that no tree names are removed.
    pub(crate) sweep: RwLock<()>,
}

/// Whether an error says that a content would have to be fetched.
pub(crate) fn absent(e: &RepoError) -> bool {
    matches!(e, RepoError::Io(e) if e.kind() == ErrorKind::WouldBlock)
}

fn failed(e: impl std::fmt::Display) -> RepoError {
    RepoError::Backend(e.to_string())
}

fn commit(tree: &ContentId) -> CommitId {
    CommitId::from_bytes(tree.digest_bytes())
}

fn tree(commit: &CommitId) -> Result<ContentId, RepoError> {
    let digest = commit.as_bytes().try_into();
    let digest = digest.map_err(|_| RepoError::UnknownCommit(commit.clone()))?;
    Ok(ContentId::from_dag_cbor_digest(digest))
}

/// What a link is to somebody who looks at the volume.
fn kind(link: &Link) -> EntryKind {
    match link {
        Link::File { size, exec, .. } => EntryKind::File {
            size: *size,
            executable: *exec,
        },
        Link::Dir { .. } => EntryKind::Dir,
        Link::Symlink { target } => EntryKind::Symlink {
            target: String::from_utf8_lossy(target).into_owned(),
        },
    }
}

impl View {
    pub(crate) fn new(journal: Journal, used: HashMap<String, u64>) -> Self {
        Self {
            journal,
            dirs: Mutex::default(),
            used: Mutex::new(used),
            sweep: RwLock::default(),
        }
    }

    pub(crate) fn used(&self) -> MutexGuard<'_, HashMap<String, u64>> {
        self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn note_use(&self, blob: &Digest) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.map_or(0, |now| now.as_millis() as u64);
        self.used().insert(blob.to_string(), now);
    }

    pub(crate) fn dir(&self, id: &ContentId) -> Result<Arc<DirNode>, RepoError> {
        let dirs = || self.dirs.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(dir) = dirs().get(id) {
            return Ok(dir.clone());
        }
        let dir: DirNode = Nodes(&self.journal.store).get_node(id).map_err(failed)?;
        let dir = Arc::new(dir);
        let mut dirs = dirs();
        if dirs.len() >= DIRS {
            dirs.clear();
        }
        dirs.insert(*id, dir.clone());
        Ok(dir)
    }

    /// What `tree` holds at `path`.
    pub(crate) fn at(&self, tree: &ContentId, path: &RepoPath) -> Result<Option<Link>, RepoError> {
        let mut link: Link = Nodes(&self.journal.store).get_node(tree).map_err(failed)?;
        for name in path.components() {
            let Link::Dir { id } = link else {
                return Ok(None);
            };
            match self.dir(&id)?.entries().get(name) {
                Some(below) => link = below.clone(),
                None => return Ok(None),
            }
        }
        Ok(Some(link))
    }

    fn now(&self, path: &RepoPath) -> Result<Link, RepoError> {
        let tree = self.journal.state().disk;
        let link = self.at(&tree, path)?;
        link.ok_or_else(|| RepoError::NotFound(path.clone()))
    }

    /// Every file and link at or below `path`.
    fn below(&self, tree: &ContentId, path: &RepoPath) -> Result<Vec<(RepoPath, Link)>, RepoError> {
        let link = self.at(tree, path)?;
        let link = link.ok_or_else(|| RepoError::NotFound(path.clone()))?;
        let (mut found, mut todo) = (Vec::new(), vec![(path.clone(), link)]);
        while let Some((path, link)) = todo.pop() {
            if let Link::Dir { id } = link {
                for (name, link) in self.dir(&id)?.entries() {
                    todo.push((path.join(name)?, link.clone()));
                }
            } else {
                found.push((path, link));
            }
        }
        Ok(found)
    }

    /// `tree` after `edits`, with the new contents stored.
    fn edited(&self, tree: ContentId, edits: Vec<Edit>) -> Result<ContentId, RepoError> {
        let store = &self.journal.store;
        let mut tree = tree;
        // Edits of single files are collected. One of a directory needs the tree
        // as it is by then.
        let mut changes: BTreeMap<RepoPath, Option<Link>> = BTreeMap::new();
        let settle = |tree: &mut ContentId, changes: &mut BTreeMap<_, _>| {
            if !changes.is_empty() {
                let changes: Vec<_> = std::mem::take(changes).into_iter().collect();
                *tree = apply(&mut Nodes(store), Some(tree), &changes).map_err(failed)?;
            }
            Ok::<(), RepoError>(())
        };
        for edit in edits {
            match edit {
                Edit::Write {
                    path,
                    mut contents,
                    executable,
                } => {
                    let digest = store.put(&mut contents).map_err(failed)?;
                    self.note_use(&digest);
                    let size = store.size(&digest).map_err(failed)?;
                    let hash = digest.as_bytes().try_into().map_err(failed)?;
                    let mode = if executable { 0o100 } else { 0 };
                    let size = size.ok_or_else(|| failed("a content is gone again"))?;
                    changes.insert(path, Some(crate::files::file_link(hash, size, mode)));
                }
                Edit::Symlink { path, target } => {
                    let target = target.into_bytes();
                    changes.insert(path, Some(Link::Symlink { target }));
                }
                Edit::Remove { path } => {
                    settle(&mut tree, &mut changes)?;
                    for (path, _) in self.below(&tree, &path)? {
                        changes.insert(path, None);
                    }
                }
                Edit::Rename { from, to } => {
                    settle(&mut tree, &mut changes)?;
                    for (path, link) in self.below(&tree, &from)? {
                        let rest = path.as_str()[from.as_str().len()..].to_owned();
                        changes.insert(path, None);
                        changes.insert(format!("{to}{rest}").parse()?, Some(link));
                    }
                    settle(&mut tree, &mut changes)?;
                }
            }
        }
        settle(&mut tree, &mut changes)?;
        Ok(tree)
    }
}

/// What only the server's side of a volume can do.
fn elsewhere<T>() -> Result<T, RepoError> {
    Err(failed("a local copy cannot do this"))
}

impl Repo for View {
    fn open_workspace(&self, id: &WorkspaceId) -> Result<Workspace, RepoError> {
        let state = self.journal.state();
        // A new id after each change that was recorded.
        let change = state.changes.last().map_or(state.base.root, |m| m.change);
        Ok(Workspace {
            id: id.clone(),
            base: commit(&state.base.root),
            pending: None,
            working_copy: CommitRef {
                commit: commit(&state.disk),
                change: ChangeId::from_bytes(change.digest_bytes()),
            },
            conflicts: Vec::new(),
        })
    }

    fn entry(&self, _: &WorkspaceId, path: &RepoPath) -> Result<Entry, RepoError> {
        Ok(Entry {
            name: path.name().unwrap_or_default().to_owned(),
            kind: kind(&self.now(path)?),
        })
    }

    fn list(&self, _: &WorkspaceId, dir: &RepoPath) -> Result<Vec<Entry>, RepoError> {
        let Link::Dir { id } = self.now(dir)? else {
            return Err(RepoError::NotADirectory(dir.clone()));
        };
        let dir = self.dir(&id)?;
        let entries = dir.entries().iter().map(|(name, link)| Entry {
            name: name.clone(),
            kind: kind(link),
        });
        Ok(entries.collect())
    }

    fn read(&self, _: &WorkspaceId, path: &RepoPath) -> Result<Box<dyn Read + Send>, RepoError> {
        let Link::File { id, .. } = self.now(path)? else {
            return Err(RepoError::NotAFile(path.clone()));
        };
        let (store, blob) = (&self.journal.store, digest(id.digest_bytes()));
        let e = match store.get(&blob) {
            Ok(content) => return Ok(content),
            Err(e) => e,
        };
        // A power cut can leave half of one. Out of the way, it can be fetched.
        if store.verify(&blob).is_ok_and(|whole| !whole) {
            store.quarantine(&blob).map_err(failed)?;
        } else if !matches!(e, BackendError::BlobNotFound(_)) {
            return Err(failed(e));
        }
        Err(io::Error::new(ErrorKind::WouldBlock, format!("{path} is not here")).into())
    }

    fn diff(&self, from: Option<&CommitId>, to: &CommitId) -> Result<Vec<Delta>, RepoError> {
        let mut nodes = Nodes(&self.journal.store);
        let tree_before = match from {
            Some(from) => tree(from)?,
            None => apply(&mut nodes, None, &[]).map_err(failed)?,
        };
        let changes = diff(&nodes, &tree_before, &tree(to)?).map_err(|e| match (e, from) {
            // All of the tree that is shown is here, so it is the other one.
            (nessie_tree::Error::Node(StoreError::NotFound(_)), Some(from)) => {
                RepoError::UnknownCommit(from.clone())
            }
            (e, _) => failed(e),
        })?;
        let deltas = changes.into_iter().map(|(path, link)| Delta {
            path,
            now: link.as_ref().map(kind),
        });
        Ok(deltas.collect())
    }

    /// The tree is changed when this returns, and the disk has it.
    fn apply(&self, id: &WorkspaceId, edits: Vec<Edit>) -> Result<Workspace, RepoError> {
        let _adding = self.sweep.read().unwrap_or_else(PoisonError::into_inner);
        let before = self.journal.state().disk;
        let after = self.edited(before, edits)?;
        // Nobody else writes the tree meanwhile: a mount calls this from one
        // flush at a time, and the trunk is taken over while it is still.
        self.journal
            .edit(|state| state.disk = after)
            .map_err(failed)?;
        self.open_workspace(id)
    }

    fn finish(&self, id: &WorkspaceId, _: &str) -> Result<Workspace, RepoError> {
        let _adding = self.sweep.read().unwrap_or_else(PoisonError::into_inner);
        let recorded = self.journal.edit(|state| {
            let tree = state.disk;
            self.journal.record(state, tree)
        });
        recorded.map_err(failed)?.map_err(failed)?;
        self.open_workspace(id)
    }

    fn trunk(&self) -> Result<CommitId, RepoError> {
        elsewhere()
    }

    fn trunk_log(&self, _: usize) -> Result<Vec<CommitInfo>, RepoError> {
        elsewhere()
    }

    fn workspaces(&self) -> Result<Vec<Workspace>, RepoError> {
        elsewhere()
    }

    fn read_side(
        &self,
        _: &WorkspaceId,
        _: &RepoPath,
        _: Side,
    ) -> Result<Box<dyn Read + Send>, RepoError> {
        elsewhere()
    }

    fn read_at(&self, _: &CommitId, _: &RepoPath) -> Result<Box<dyn Read + Send>, RepoError> {
        elsewhere()
    }

    fn rebase(&self, _: &WorkspaceId) -> Result<Workspace, RepoError> {
        elsewhere()
    }

    fn land(&self, _: &WorkspaceId, _: &CommitId) -> Result<LandOutcome, RepoError> {
        elsewhere()
    }

    fn reconcile(
        &self,
        _: &WorkspaceId,
        _: &CommitId,
        _: Vec<(RepoPath, Verdict)>,
        _: &str,
    ) -> Result<LandOutcome, RepoError> {
        elsewhere()
    }

    fn submit(
        &self,
        _: &WorkspaceId,
        _: &CommitId,
        _: Vec<Edit>,
        _: Vec<Edit>,
        _: &str,
    ) -> Result<Workspace, RepoError> {
        elsewhere()
    }

    fn operations(&self, _: usize) -> Result<Vec<Operation>, RepoError> {
        elsewhere()
    }

    fn prune(&self, _: usize) -> Result<Pruned, RepoError> {
        elsewhere()
    }
}
