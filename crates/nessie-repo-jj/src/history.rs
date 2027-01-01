//! Workspaces and the trunk: where a workspace stands, and the steps that
//! move it. Each step either commits one operation or returns before starting
//! a transaction.

use crate::edit::{self, Staged};
use crate::tree;
use crate::volume::{
    Result, Volume, backend, bookmark, commit_id, commit_ref, first_parent, workspace_name,
};
use futures::StreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{MutableRepo, Repo as _};
use jj_lib::rewrite::rebase_commit;
use nessie_repo::{CommitInfo, LandOutcome, RepoError, RepoPath, Verdict, Workspace, WorkspaceId};

/// Where one workspace stands, read from the commit graph. Nothing else
/// records it.
struct Stack {
    working_copy: Commit,
    /// The working copy's parent: the pending change, or the base when
    /// nothing is pending.
    parent: Commit,
    /// Whether `parent` is on the trunk. A parent that is not is pending.
    parent_landed: bool,
}

impl Stack {
    fn pending(&self) -> Option<&Commit> {
        (!self.parent_landed).then_some(&self.parent)
    }

    /// The trunk commit the workspace's changes sit on.
    fn base(&self) -> Result<&CommitId> {
        match self.pending() {
            Some(pending) => first_parent(pending),
            None => Ok(self.parent.id()),
        }
    }
}

impl Volume {
    /// The workspace's working-copy commit.
    pub(crate) async fn working_copy(&self, id: &WorkspaceId) -> Result<Commit> {
        let commit = self
            .repo
            .view()
            .get_wc_commit_id(&workspace_name(id))
            .ok_or_else(|| RepoError::UnknownWorkspace(id.clone()))?;
        let store = self.repo.store();
        store.get_commit_async(commit).await.map_err(backend)
    }

    async fn stack(&self, id: &WorkspaceId) -> Result<Stack> {
        let working_copy = self.working_copy(id).await?;
        let store = self.repo.store();
        let parent = store
            .get_commit_async(first_parent(&working_copy)?)
            .await
            .map_err(backend)?;
        let parent_landed = self
            .repo
            .index()
            .is_ancestor(parent.id(), &self.trunk()?)
            .await
            .map_err(backend)?;
        Ok(Stack {
            working_copy,
            parent,
            parent_landed,
        })
    }

    /// The workspace's working-copy tree, and the tree of the trunk commit
    /// the workspace sits on.
    pub(crate) async fn trees(&self, id: &WorkspaceId) -> Result<(MergedTree, MergedTree)> {
        let stack = self.stack(id).await?;
        let store = self.repo.store();
        let base = store
            .get_commit_async(stack.base()?)
            .await
            .map_err(backend)?;
        Ok((stack.working_copy.tree(), base.tree()))
    }

    async fn describe(&self, id: &WorkspaceId) -> Result<Workspace> {
        let stack = self.stack(id).await?;
        Ok(Workspace {
            id: id.clone(),
            base: commit_id(stack.base()?),
            pending: stack.pending().map(commit_ref),
            working_copy: commit_ref(&stack.working_copy),
            conflicts: self
                .conflicts(&stack.working_copy.tree(), stack.base()?)
                .await?,
        })
    }

    pub(crate) async fn workspaces(&self) -> Result<Vec<Workspace>> {
        let mut ids = Vec::new();
        for name in self.repo.view().wc_commit_ids().keys() {
            let id = name
                .as_str()
                .split_once('/')
                .and_then(|(login, name)| WorkspaceId::new(login, name).ok())
                .ok_or_else(|| {
                    RepoError::Backend(format!("{:?} is not a workspace name", name.as_str()))
                })?;
            ids.push(id);
        }
        // jj orders by the joined name, the contract by login and then name.
        ids.sort();
        let mut workspaces = Vec::with_capacity(ids.len());
        for id in &ids {
            workspaces.push(self.describe(id).await?);
        }
        Ok(workspaces)
    }

    pub(crate) async fn trunk_log(&self, limit: usize) -> Result<Vec<CommitInfo>> {
        let store = self.repo.store().clone();
        let root = store.root_commit_id();
        let mut log = Vec::new();
        let mut next = self.trunk()?;
        while log.len() < limit && next != *root {
            let commit = store.get_commit_async(&next).await.map_err(backend)?;
            // jj gives the first commit its own root commit as a parent. Git
            // has no such commit and neither does the contract.
            let parents: Vec<_> = commit
                .parent_ids()
                .iter()
                .filter(|parent| *parent != root)
                .map(commit_id)
                .collect();
            let reference = commit_ref(&commit);
            log.push(CommitInfo {
                id: reference.commit,
                change: reference.change,
                // A commit the server authored is the volume's own, such as
                // its first. The first commit of an imported history is not.
                author: match self.is_server(commit.author()) {
                    true => String::new(),
                    false => commit.author().name.clone(),
                },
                description: commit.description().to_owned(),
                parents,
            });
            next = first_parent(&commit)?.clone();
        }
        Ok(log)
    }

    pub(crate) async fn open_workspace(&mut self, id: &WorkspaceId) -> Result<Workspace> {
        let name = workspace_name(id);
        if self.repo.view().get_wc_commit_id(&name).is_none() {
            let store = self.repo.store().clone();
            let trunk = store
                .get_commit_async(&self.trunk()?)
                .await
                .map_err(backend)?;
            let mut tx = self.repo.start_transaction();
            let repo = tx.repo_mut();
            self.start_on(repo, id, &trunk).await?;
            self.commit(tx, format!("open workspace {id}")).await?;
        }
        self.describe(id).await
    }

    /// Give the workspace a new, empty working copy on top of `parent`.
    async fn start_on(
        &self,
        repo: &mut MutableRepo,
        id: &WorkspaceId,
        parent: &Commit,
    ) -> Result<()> {
        let fresh = repo
            .new_commit(vec![parent.id().clone()], parent.tree())
            .set_author(self.author(id))
            .write()
            .await
            .map_err(backend)?;
        let target = fresh.id().clone();
        repo.set_wc_commit(workspace_name(id), target.clone())
            .map_err(backend)?;
        repo.set_local_bookmark_target(RefName::new(&bookmark(id)), RefTarget::normal(target));
        Ok(())
    }

    pub(crate) async fn submit(
        &mut self,
        id: &WorkspaceId,
        base: &nessie_repo::CommitId,
        before: Vec<Staged>,
        edits: Vec<Staged>,
        description: &str,
    ) -> Result<Workspace> {
        let stack = self.stack(id).await?;
        let saved = stack.working_copy.tree_ids() != stack.parent.tree_ids();
        if stack.pending().is_some() || saved {
            return Err(RepoError::Busy(id.clone()));
        }
        let seen = edit::apply_all(self.tree_of(base).await?, before).await?;
        let made = edit::apply_all(seen.clone(), edits).await?;
        let trunk = self.trunk()?;
        let store = self.repo.store();
        let on = store.get_commit_async(&trunk).await.map_err(backend)?;
        // The merge a rebase makes: what turned `seen` into `made`, on the trunk.
        let label = |what: &str| format!("{what} {id}");
        let tree = MergedTree::merge(Merge::from_vec(vec![
            (on.tree(), "trunk".to_owned()),
            (seen, label("what was seen by")),
            (made, label("change of")),
        ]))
        .await
        .map_err(backend)?;
        let mut tx = self.repo.start_transaction();
        let repo = tx.repo_mut();
        let sealed = repo
            .new_commit(vec![trunk], tree)
            .set_description(description)
            .set_author(self.author(id))
            .write()
            .await
            .map_err(backend)?;
        self.start_on(repo, id, &sealed).await?;
        // It was empty, and nothing names it by now.
        repo.record_abandoned_commit(&stack.working_copy);
        repo.rebase_descendants().await.map_err(backend)?;
        self.commit(tx, format!("submit {id}: {description}"))
            .await?;
        self.describe(id).await
    }

    pub(crate) async fn apply(
        &mut self,
        id: &WorkspaceId,
        edits: Vec<Staged>,
    ) -> Result<Workspace> {
        let working_copy = self.working_copy(id).await?;
        let tree = edit::apply_all(working_copy.tree(), edits).await?;
        if tree.tree_ids() != working_copy.tree_ids() {
            let mut tx = self.repo.start_transaction();
            let repo = tx.repo_mut();
            let rewrite = repo.rewrite_commit(&working_copy).await.set_tree(tree);
            rewrite.write().await.map_err(backend)?;
            repo.rebase_descendants().await.map_err(backend)?;
            self.commit(tx, format!("save {id}")).await?;
        }
        self.describe(id).await
    }

    pub(crate) async fn finish(
        &mut self,
        id: &WorkspaceId,
        description: &str,
    ) -> Result<Workspace> {
        let stack = self.stack(id).await?;
        if stack.working_copy.tree_ids() != stack.parent.tree_ids() {
            let mut tx = self.repo.start_transaction();
            let repo = tx.repo_mut();
            let sealed = match stack.pending() {
                // Fold: the pending change takes the working copy's content.
                // The working copy sits on top of it, so its tree holds both.
                Some(pending) => {
                    let rewrite = repo.rewrite_commit(pending).await;
                    rewrite.set_tree(stack.working_copy.tree())
                }
                None => repo.rewrite_commit(&stack.working_copy).await,
            }
            .set_description(description)
            // Authored when it is finished. The working copy it grew in was
            // made at the last finish, or when the workspace was opened.
            .set_author(self.author(id))
            .write()
            .await
            .map_err(backend)?;
            self.start_on(repo, id, &sealed).await?;
            if stack.pending().is_some() {
                // The old working copy is folded in. Nothing names it by now,
                // so abandoning it only keeps it from being carried along.
                repo.record_abandoned_commit(&stack.working_copy);
            }
            repo.rebase_descendants().await.map_err(backend)?;
            self.commit(tx, format!("finish {id}: {description}"))
                .await?;
        }
        self.describe(id).await
    }

    pub(crate) async fn rebase(&mut self, id: &WorkspaceId) -> Result<Workspace> {
        let stack = self.stack(id).await?;
        let trunk = self.trunk()?;
        if *stack.base()? != trunk {
            let oldest = stack.pending().unwrap_or(&stack.working_copy).clone();
            let mut tx = self.repo.start_transaction();
            let repo = tx.repo_mut();
            rebase_commit(repo, oldest, vec![trunk])
                .await
                .map_err(backend)?;
            // Carries the working copy along when the pending change moved,
            // and moves the workspace and its bookmark to the new commits.
            repo.rebase_descendants().await.map_err(backend)?;
            self.commit(tx, format!("rebase {id}")).await?;
        }
        self.describe(id).await
    }

    pub(crate) async fn land(
        &mut self,
        id: &WorkspaceId,
        expected_trunk: &nessie_repo::CommitId,
    ) -> Result<LandOutcome> {
        let stack = self.stack(id).await?;
        let Some(pending) = stack.pending() else {
            return Ok(LandOutcome::NothingToLand);
        };
        let trunk = self.trunk()?;
        if expected_trunk.as_bytes() != trunk.as_bytes() {
            return Ok(LandOutcome::TrunkMoved {
                trunk: commit_id(&trunk),
            });
        }
        if *stack.base()? != trunk {
            return Ok(LandOutcome::NotFastForward);
        }
        if pending.has_conflict() {
            return Ok(LandOutcome::Conflicted);
        }
        self.move_trunk(pending.id(), format!("land {id}")).await?;
        Ok(LandOutcome::Landed {
            trunk: commit_id(pending.id()),
        })
    }

    pub(crate) async fn reconcile(
        &mut self,
        id: &WorkspaceId,
        expected_trunk: &nessie_repo::CommitId,
        verdicts: Vec<(RepoPath, Verdict)>,
        description: &str,
    ) -> Result<LandOutcome> {
        let stack = self.stack(id).await?;
        let Some(pending) = stack.pending() else {
            return Ok(LandOutcome::NothingToLand);
        };
        let trunk = self.trunk()?;
        if expected_trunk.as_bytes() != trunk.as_bytes() {
            return Ok(LandOutcome::TrunkMoved {
                trunk: commit_id(&trunk),
            });
        }
        if *stack.base()? != trunk {
            return Ok(LandOutcome::NotFastForward);
        }
        let store = self.repo.store().clone();
        let trunk_tree = store
            .get_commit_async(&trunk)
            .await
            .map_err(backend)?
            .tree();
        let working_tree = stack.working_copy.tree();

        // Each conflict in the pending change: its path, its three sides if
        // it has them, and whether the working copy still holds it.
        let mut conflicts = Vec::new();
        let mut stream = pending.tree().conflicts();
        while let Some((jj_path, value)) = stream.next().await {
            let value = value.map_err(backend)?;
            let at_trunk = trunk_tree.path_value(&jj_path).await.map_err(backend)?;
            let sides = at_trunk
                .as_resolved()
                .and_then(|at_trunk| tree::three_sides(&value, at_trunk));
            let untouched = working_tree.path_value(&jj_path).await.map_err(backend)? == value;
            let path = RepoPath::parse(jj_path.as_internal_file_string())
                .map_err(|err| RepoError::Backend(err.to_string()))?;
            conflicts.push((path, sides, untouched));
        }
        let found = |path: &RepoPath| conflicts.iter().find(|(p, ..)| p == path);
        if conflicts.is_empty() {
            return self.land(id, expected_trunk).await;
        }
        let settles = |(path, sides, untouched): &(RepoPath, Option<_>, bool)| {
            sides.is_some() && *untouched && verdicts.iter().any(|(p, _)| p == path)
        };
        if !conflicts.iter().all(settles) {
            return Ok(LandOutcome::Conflicted);
        }

        // The change as its author saved it, then the verdicts on top.
        let mut settled = pending.tree();
        for (path, sides, _) in &conflicts {
            if let Some([_, _, incoming]) = sides {
                settled = edit::set(settled, path, incoming.clone()).await?;
            }
        }
        let settled = settled.resolve().await.map_err(backend)?;
        let mut reconciled = settled.clone();
        for (path, verdict) in &verdicts {
            let Some((_, Some([_, at_trunk, incoming]), _)) = found(path) else {
                continue;
            };
            match verdict {
                Verdict::TakeIncoming => {}
                Verdict::TakeTrunk => {
                    reconciled = edit::set(reconciled, path, at_trunk.clone()).await?;
                }
                Verdict::KeepBoth { sibling } => {
                    if sibling.is_root() || tree::node_at(&reconciled, sibling).await?.is_some() {
                        return Err(RepoError::InvalidPath(format!(
                            "{sibling} cannot take the other side of {path}"
                        )));
                    }
                    edit::check_parents(&reconciled, sibling).await?;
                    reconciled = edit::set(reconciled, sibling, incoming.clone()).await?;
                    reconciled = edit::set(reconciled, path, at_trunk.clone()).await?;
                }
            }
        }

        let mut tx = self.repo.start_transaction();
        let repo = tx.repo_mut();
        // Rewritten in place: it keeps its change id, author and description.
        let rewrite = repo.rewrite_commit(pending).await.set_tree(settled.clone());
        let mut head = rewrite.write().await.map_err(backend)?;
        if reconciled.tree_ids() != settled.tree_ids() {
            // Authored by the server's own identity, as jj's settings name it.
            head = repo
                .new_commit(vec![head.id().clone()], reconciled)
                .set_description(description)
                .write()
                .await
                .map_err(backend)?;
        }
        // Carry what the working copy saved elsewhere onto the new trunk.
        // This also moves the workspace and its bookmark.
        rebase_commit(repo, stack.working_copy.clone(), vec![head.id().clone()])
            .await
            .map_err(backend)?;
        repo.rebase_descendants().await.map_err(backend)?;
        self.point_trunk(repo, head.id())?;
        self.commit(tx, format!("reconcile {id}")).await?;
        Ok(LandOutcome::Landed {
            trunk: commit_id(head.id()),
        })
    }
}
