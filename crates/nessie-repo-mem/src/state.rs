//! The volume's state and the steps that change it. Each step either changes
//! the state and logs one operation, or returns before touching anything.

use crate::tree::{self, Tree};
use nessie_repo::{
    ChangeId, CommitId, CommitRef, Conflict, LandOutcome, Operation, OperationId, Pruned,
    RepoError, Sides, Workspace, WorkspaceId,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

pub(crate) struct Commit {
    pub(crate) change: ChangeId,
    pub(crate) parent: Option<CommitId>,
    pub(crate) author: String,
    pub(crate) description: String,
    pub(crate) tree: Arc<Tree>,
}

/// Where one workspace stands. `pending`, when present, is the parent of
/// `working_copy` and a child of `base`.
#[derive(Clone)]
pub(crate) struct Slot {
    base: CommitId,
    pending: Option<CommitId>,
    working_copy: CommitId,
}

pub(crate) struct State {
    commits: HashMap<CommitId, Commit>,
    pub(crate) trunk: CommitId,
    pub(crate) workspaces: BTreeMap<WorkspaceId, Slot>,
    /// Oldest first.
    pub(crate) operations: Vec<Operation>,
    minted: u64,
}

impl State {
    pub(crate) fn new() -> Self {
        let mut state = Self {
            commits: HashMap::new(),
            trunk: CommitId::from_bytes([]),
            workspaces: BTreeMap::new(),
            operations: Vec::new(),
            minted: 0,
        };
        let change = state.mint_change();
        state.trunk = state.add_commit(change, None, "", "create volume", Arc::default());
        state.log("create volume".to_owned());
        state
    }

    /// The next sequence number, as id bytes. See the crate documentation.
    fn mint(&mut self) -> [u8; 8] {
        self.minted += 1;
        self.minted.to_be_bytes()
    }

    fn mint_change(&mut self) -> ChangeId {
        ChangeId::from_bytes(self.mint())
    }

    fn add_commit(
        &mut self,
        change: ChangeId,
        parent: Option<CommitId>,
        author: &str,
        description: &str,
        tree: Arc<Tree>,
    ) -> CommitId {
        let id = CommitId::from_bytes(self.mint());
        let commit = Commit {
            change,
            parent,
            author: author.to_owned(),
            description: description.to_owned(),
            tree,
        };
        self.commits.insert(id.clone(), commit);
        id
    }

    fn log(&mut self, description: String) {
        let id = OperationId::from_bytes(self.mint());
        self.operations.push(Operation { id, description });
    }

    pub(crate) fn commit(&self, id: &CommitId) -> Result<&Commit, RepoError> {
        self.commits
            .get(id)
            .ok_or_else(|| RepoError::Backend(format!("commit {id} is missing")))
    }

    fn slot(&self, id: &WorkspaceId) -> Result<&Slot, RepoError> {
        self.workspaces
            .get(id)
            .ok_or_else(|| RepoError::UnknownWorkspace(id.clone()))
    }

    /// The tree of the workspace's working copy.
    pub(crate) fn working_tree(&self, id: &WorkspaceId) -> Result<&Tree, RepoError> {
        Ok(&self.commit(&self.slot(id)?.working_copy)?.tree)
    }

    pub(crate) fn describe(&self, id: &WorkspaceId) -> Result<Workspace, RepoError> {
        let slot = self.slot(id)?;
        let commit_ref = |commit: &CommitId| -> Result<CommitRef, RepoError> {
            Ok(CommitRef {
                change: self.commit(commit)?.change.clone(),
                commit: commit.clone(),
            })
        };
        Ok(Workspace {
            id: id.clone(),
            base: slot.base.clone(),
            pending: slot.pending.as_ref().map(commit_ref).transpose()?,
            working_copy: commit_ref(&slot.working_copy)?,
            conflicts: tree::conflicts(self.working_tree(id)?)
                .map(|(path, sides)| Conflict {
                    path: path.clone(),
                    sides: Some(Sides {
                        base: sides.base.kind(),
                        trunk: sides.trunk.kind(),
                        incoming: sides.incoming.kind(),
                    }),
                })
                .collect(),
        })
    }

    pub(crate) fn create_workspace(&mut self, id: &WorkspaceId) -> Result<(), RepoError> {
        let tree = Arc::clone(&self.commit(&self.trunk)?.tree);
        let (base, change) = (self.trunk.clone(), self.mint_change());
        let working_copy = self.add_commit(change, Some(base.clone()), id.login(), "", tree);
        let slot = Slot {
            base,
            pending: None,
            working_copy,
        };
        self.workspaces.insert(id.clone(), slot);
        self.log(format!("open workspace {id}"));
        Ok(())
    }

    /// Replace the working copy's content with `tree`, keeping its change id.
    pub(crate) fn save(&mut self, id: &WorkspaceId, tree: Tree) -> Result<(), RepoError> {
        let slot = self.slot(id)?.clone();
        let current = self.commit(&slot.working_copy)?;
        if *current.tree == tree {
            return Ok(());
        }
        let (change, parent) = (current.change.clone(), current.parent.clone());
        let working_copy = self.add_commit(change, parent, id.login(), "", Arc::new(tree));
        self.workspaces.insert(
            id.clone(),
            Slot {
                working_copy,
                ..slot
            },
        );
        self.log(format!("save {id}"));
        Ok(())
    }

    pub(crate) fn finish(&mut self, id: &WorkspaceId, description: &str) -> Result<(), RepoError> {
        let slot = self.slot(id)?.clone();
        let working = self.commit(&slot.working_copy)?;
        let parent = self.commit(slot.pending.as_ref().unwrap_or(&slot.base))?;
        if working.tree == parent.tree {
            return Ok(());
        }
        let tree = Arc::clone(&working.tree);
        // Folding into a pending change keeps that change's id. Because the
        // working copy sits on top of it, its tree already holds both.
        let change = match slot.pending {
            Some(_) => parent.change.clone(),
            None => working.change.clone(),
        };
        let base = Some(slot.base.clone());
        let sealed = self.add_commit(change, base, id.login(), description, Arc::clone(&tree));
        let fresh = self.mint_change();
        let working_copy = self.add_commit(fresh, Some(sealed.clone()), id.login(), "", tree);
        let slot = Slot {
            base: slot.base,
            pending: Some(sealed),
            working_copy,
        };
        self.workspaces.insert(id.clone(), slot);
        self.log(format!("finish {id}: {description}"));
        Ok(())
    }

    pub(crate) fn rebase(&mut self, id: &WorkspaceId) -> Result<(), RepoError> {
        let slot = self.slot(id)?.clone();
        if slot.base == self.trunk {
            return Ok(());
        }
        let trunk = self.trunk.clone();
        // The commit the working copy sat on, and the one it will sit on.
        let mut old_parent = Arc::clone(&self.commit(&slot.base)?.tree);
        let mut new_parent = Arc::clone(&self.commit(&trunk)?.tree);
        let mut new_parent_id = trunk.clone();
        let mut pending = None;
        if let Some(old) = &slot.pending {
            let sealed = self.commit(old)?;
            let moved = Arc::new(tree::merge(&old_parent, &new_parent, &sealed.tree));
            let (change, description) = (sealed.change.clone(), sealed.description.clone());
            old_parent = Arc::clone(&sealed.tree);
            new_parent = Arc::clone(&moved);
            new_parent_id =
                self.add_commit(change, Some(trunk.clone()), id.login(), &description, moved);
            pending = Some(new_parent_id.clone());
        }
        let working = self.commit(&slot.working_copy)?;
        let moved = Arc::new(tree::merge(&old_parent, &new_parent, &working.tree));
        let change = working.change.clone();
        let working_copy = self.add_commit(change, Some(new_parent_id), id.login(), "", moved);
        let slot = Slot {
            base: trunk,
            pending,
            working_copy,
        };
        self.workspaces.insert(id.clone(), slot);
        self.log(format!("rebase {id}"));
        Ok(())
    }

    pub(crate) fn land(
        &mut self,
        id: &WorkspaceId,
        expected_trunk: &CommitId,
    ) -> Result<LandOutcome, RepoError> {
        let slot = self.slot(id)?.clone();
        let Some(pending) = slot.pending else {
            return Ok(LandOutcome::NothingToLand);
        };
        if *expected_trunk != self.trunk {
            return Ok(LandOutcome::TrunkMoved {
                trunk: self.trunk.clone(),
            });
        }
        if slot.base != self.trunk {
            return Ok(LandOutcome::NotFastForward);
        }
        if tree::conflicts(&self.commit(&pending)?.tree)
            .next()
            .is_some()
        {
            return Ok(LandOutcome::Conflicted);
        }
        self.trunk = pending.clone();
        let slot = Slot {
            base: pending.clone(),
            pending: None,
            working_copy: slot.working_copy,
        };
        self.workspaces.insert(id.clone(), slot);
        self.log(format!("land {id}"));
        Ok(LandOutcome::Landed { trunk: pending })
    }

    pub(crate) fn prune(&mut self, keep: usize) -> Pruned {
        let excess = self.operations.len().saturating_sub(keep);
        let last = self.operations.drain(..excess).next_back();
        if let Some(last) = last {
            self.log(format!(
                "prune: forgot {excess} operations through {}",
                last.id
            ));
        }
        self.collect_garbage();
        Pruned { operations: excess }
    }

    /// Drop every commit that neither the trunk nor a workspace leads to.
    fn collect_garbage(&mut self) {
        let mut live = HashSet::new();
        let heads = self.workspaces.values().map(|slot| &slot.working_copy);
        for head in heads.chain([&self.trunk]) {
            let mut next = Some(head);
            while let Some(id) = next.filter(|id| live.insert((*id).clone())) {
                next = self.commits.get(id).and_then(|c| c.parent.as_ref());
            }
        }
        self.commits.retain(|id, _| live.contains(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pruning_drops_the_commits_nothing_leads_to() {
        let mut state = State::new();
        let id = WorkspaceId::new("alice", "laptop").expect("valid id");
        state.create_workspace(&id).expect("create");
        for n in 0..5u8 {
            let mut tree = Tree::new();
            let path = "f".parse().expect("valid path");
            let data = [n].as_slice().into();
            tree::place(
                &mut tree,
                path,
                tree::Node::File {
                    data,
                    executable: false,
                },
            )
            .expect("place");
            state.save(&id, tree).expect("save");
        }
        assert_eq!(
            state.commits.len(),
            7,
            "root, the first working copy, five saves"
        );
        state.prune(usize::MAX);
        assert_eq!(
            state.commits.len(),
            2,
            "only the root and the working copy are live"
        );
        assert_eq!(state.working_tree(&id).expect("tree").len(), 1);
    }
}
