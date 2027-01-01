//! In-memory reference implementation of [`Repo`].
//!
//! `MemRepo` exists so that the `nessie-repo-conformance` suite is checked
//! against an implementation small enough to read in one sitting, and so that
//! the layers above the contract can be tested without a real store. It keeps
//! one volume in a mutex-guarded map and stores nothing.
//!
//! Two things differ from a durable implementation, both inside what the
//! contract leaves open:
//!
//! - **Ids are sequence numbers.** Nothing here is persisted or sent anywhere,
//!   so there are no stored bytes to derive an id from. A durable
//!   implementation derives commit and operation ids from content.
//! - **Merging is per path.** Two changes to one file conflict even when they
//!   touch different lines. The contract leaves that granularity open.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod state;
mod tree;

use nessie_repo::{
    CommitId, CommitInfo, Delta, Edit, Entry, EntryKind, LandOutcome, Operation, Pruned, Repo,
    RepoError, RepoPath, Side, Verdict, Workspace, WorkspaceId,
};
use state::State;
use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::sync::{Arc, Mutex, MutexGuard};
use tree::{Held, Node, Tree};

/// One in-memory volume. See the crate documentation.
pub struct MemRepo {
    state: Mutex<State>,
}

impl MemRepo {
    /// A new, empty volume: a trunk of one commit with no files.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("mem repo mutex poisoned")
    }
}

impl Default for MemRepo {
    fn default() -> Self {
        Self::new()
    }
}

/// An edit with its content already read, so no reader is touched under the lock.
enum Staged {
    Place(RepoPath, Node),
    Remove(RepoPath),
    Rename(RepoPath, RepoPath),
}

fn stage(edit: Edit) -> Result<Staged, RepoError> {
    Ok(match edit {
        Edit::Write {
            path,
            mut contents,
            executable,
        } => {
            let mut data = Vec::new();
            contents.read_to_end(&mut data)?;
            Staged::Place(
                path,
                Node::File {
                    data: data.into(),
                    executable,
                },
            )
        }
        Edit::Symlink { path, target } => Staged::Place(path, Node::Symlink(target)),
        Edit::Remove { path } => Staged::Remove(path),
        Edit::Rename { from, to } => Staged::Rename(from, to),
    })
}

fn stage_all(edits: Vec<Edit>) -> Result<Vec<Staged>, RepoError> {
    edits.into_iter().map(stage).collect()
}

fn edit(tree: &mut Tree, edits: Vec<Staged>) -> Result<(), RepoError> {
    for edit in edits {
        match edit {
            Staged::Place(path, node) => tree::place(tree, path, node)?,
            Staged::Remove(path) => drop(tree::remove(tree, &path)?),
            Staged::Rename(from, to) => tree::rename(tree, &from, &to)?,
        }
    }
    Ok(())
}

impl Repo for MemRepo {
    fn trunk(&self) -> Result<CommitId, RepoError> {
        Ok(self.lock().trunk.clone())
    }

    fn trunk_log(&self, limit: usize) -> Result<Vec<CommitInfo>, RepoError> {
        let state = self.lock();
        let mut log = Vec::new();
        let mut next = Some(state.trunk.clone());
        while let Some(id) = next.filter(|_| log.len() < limit) {
            let commit = state.commit(&id)?;
            next = commit.parent.clone();
            log.push(CommitInfo {
                id,
                change: commit.change.clone(),
                parents: commit.parent.iter().cloned().collect(),
                author: commit.author.clone(),
                description: commit.description.clone(),
            });
        }
        Ok(log)
    }

    fn workspaces(&self) -> Result<Vec<Workspace>, RepoError> {
        let state = self.lock();
        state
            .workspaces
            .keys()
            .map(|id| state.describe(id))
            .collect()
    }

    fn open_workspace(&self, id: &WorkspaceId) -> Result<Workspace, RepoError> {
        let mut state = self.lock();
        if !state.workspaces.contains_key(id) {
            state.create_workspace(id)?;
        }
        state.describe(id)
    }

    fn entry(&self, workspace: &WorkspaceId, path: &RepoPath) -> Result<Entry, RepoError> {
        let state = self.lock();
        let kind = tree::kind_at(state.working_tree(workspace)?, path)
            .ok_or_else(|| RepoError::NotFound(path.clone()))?;
        Ok(Entry {
            name: path.name().unwrap_or_default().to_owned(),
            kind,
        })
    }

    fn list(&self, workspace: &WorkspaceId, dir: &RepoPath) -> Result<Vec<Entry>, RepoError> {
        let state = self.lock();
        let tree = state.working_tree(workspace)?;
        if tree.contains_key(dir) {
            return Err(RepoError::NotADirectory(dir.clone()));
        }
        if !tree::is_dir(tree, dir) {
            return Err(RepoError::NotFound(dir.clone()));
        }
        let skip = if dir.is_root() {
            0
        } else {
            dir.as_str().len() + 1
        };
        let mut entries = BTreeMap::new();
        for (path, node) in tree::under(tree, dir) {
            match path.as_str()[skip..].split_once('/') {
                Some((name, _)) => entries.insert(name, EntryKind::Dir),
                None => entries.insert(&path.as_str()[skip..], node.kind()),
            };
        }
        Ok(entries
            .into_iter()
            .map(|(name, kind)| Entry {
                name: name.to_owned(),
                kind,
            })
            .collect())
    }

    fn read(
        &self,
        workspace: &WorkspaceId,
        path: &RepoPath,
    ) -> Result<Box<dyn Read + Send>, RepoError> {
        let state = self.lock();
        let data = tree::file(state.working_tree(workspace)?, path)?;
        Ok(Box::new(Cursor::new(data)))
    }

    fn read_side(
        &self,
        workspace: &WorkspaceId,
        path: &RepoPath,
        side: Side,
    ) -> Result<Box<dyn Read + Send>, RepoError> {
        let state = self.lock();
        let Some(Node::Conflict(sides)) = state.working_tree(workspace)?.get(path) else {
            return Err(RepoError::NotFound(path.clone()));
        };
        let held = match side {
            Side::Base => &sides.base,
            Side::Trunk => &sides.trunk,
            Side::Incoming => &sides.incoming,
        };
        match held {
            Held::Leaf(Node::File { data, .. }) => Ok(Box::new(Cursor::new(Arc::clone(data)))),
            Held::Nothing => Err(RepoError::NotFound(path.clone())),
            Held::Dir(_) | Held::Leaf(_) => Err(RepoError::NotAFile(path.clone())),
        }
    }

    fn diff(&self, from: Option<&CommitId>, to: &CommitId) -> Result<Vec<Delta>, RepoError> {
        let state = self.lock();
        let to = &state.commit(to)?.tree;
        Ok(match from {
            Some(from) => tree::diff(&state.commit(from)?.tree, to),
            None => tree::diff(&Tree::new(), to),
        })
    }

    fn read_at(
        &self,
        commit: &CommitId,
        path: &RepoPath,
    ) -> Result<Box<dyn Read + Send>, RepoError> {
        let data = tree::file(&self.lock().commit(commit)?.tree, path)?;
        Ok(Box::new(Cursor::new(data)))
    }

    fn apply(&self, workspace: &WorkspaceId, edits: Vec<Edit>) -> Result<Workspace, RepoError> {
        let staged = stage_all(edits)?;
        let mut state = self.lock();
        let mut tree = state.working_tree(workspace)?.clone();
        edit(&mut tree, staged)?;
        state.save(workspace, tree)?;
        state.describe(workspace)
    }

    fn finish(&self, workspace: &WorkspaceId, description: &str) -> Result<Workspace, RepoError> {
        let mut state = self.lock();
        state.finish(workspace, description)?;
        state.describe(workspace)
    }

    fn rebase(&self, workspace: &WorkspaceId) -> Result<Workspace, RepoError> {
        let mut state = self.lock();
        state.rebase(workspace)?;
        state.describe(workspace)
    }

    fn land(
        &self,
        workspace: &WorkspaceId,
        expected_trunk: &CommitId,
    ) -> Result<LandOutcome, RepoError> {
        self.lock().land(workspace, expected_trunk)
    }

    fn reconcile(
        &self,
        workspace: &WorkspaceId,
        expected_trunk: &CommitId,
        verdicts: Vec<(RepoPath, Verdict)>,
        description: &str,
    ) -> Result<LandOutcome, RepoError> {
        self.lock()
            .reconcile(workspace, expected_trunk, &verdicts, description)
    }

    fn submit(
        &self,
        workspace: &WorkspaceId,
        base: &CommitId,
        before: Vec<Edit>,
        edits: Vec<Edit>,
        description: &str,
    ) -> Result<Workspace, RepoError> {
        let (before, edits) = (stage_all(before)?, stage_all(edits)?);
        let mut state = self.lock();
        state.check_idle(workspace)?;
        let mut seen = (*state.commit(base)?.tree).clone();
        edit(&mut seen, before)?;
        let mut made = seen.clone();
        edit(&mut made, edits)?;
        state.submit(workspace, &seen, &made, description)?;
        state.describe(workspace)
    }

    fn operations(&self, limit: usize) -> Result<Vec<Operation>, RepoError> {
        Ok(self
            .lock()
            .operations
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect())
    }

    fn prune(&self, keep: usize) -> Result<Pruned, RepoError> {
        Ok(self.lock().prune(keep))
    }
}
