//! Git-backed implementation of [`Repo`]: a volume whose history is stored by
//! `jj-lib` in a bare git repository.
//!
//! A volume is one directory holding two things: `git`, a bare git repository
//! any git tool can read, and `jj`, the `jj-lib` repository that keeps the
//! workspaces and the operation log.
//!
//! # How the contract maps
//!
//! - The **trunk** is one git branch. It is the only name under `refs/heads/`,
//!   and it moves only in [`Repo::land`], by compare-and-swap on the git
//!   reference. If git refuses, the landing fails and nothing has moved.
//! - A **workspace** is a jj workspace with no checkout on disk: a name,
//!   `<login>/<name>`, that points at a working-copy commit. A bookmark
//!   `clients/<login>/<name>` follows it. Neither is exported to git.
//! - The **pending** change is the working copy's parent, while that parent is
//!   not on the trunk. Nothing else records it.
//! - A **conflict** is stored in the commit by jj. Merging is jj's, so two
//!   edits to different lines of one file combine.
//!   The trunk's side of a conflict is what the workspace's base commit
//!   holds at the path, and the incoming side is the other one jj added.
//! - Commits are authored by the workspace's login and committed by the
//!   server identity in [`JjConfig`].
//!
//! # One writer thread
//!
//! `jj-lib`'s futures are not `Send`, and two transactions on one repository
//! at once diverge. So a [`JjRepo`] owns one thread that owns every `jj-lib`
//! value. Each [`Repo`] method sends that thread a request and waits for the
//! reply, which serializes the callers as the contract asks.
//!
//! # What it needs from the host
//!
//! [`Repo::prune`] collects garbage through `jj-lib`, which runs `git gc`, so
//! the `git` executable must be on `PATH` for that one method. When that step
//! fails the operations are already forgotten, and pruning again retries it.
//! Nothing else runs a program.
//!
//! No `jj-lib` type appears in this crate's public API.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod edit;
mod history;
mod oplog;
#[cfg(test)]
mod tests;
mod tree;
mod volume;
mod writer;

use nessie_repo::{
    CommitId, CommitInfo, Delta, Edit, Entry, LandOutcome, Operation, Pruned, Repo, RepoError,
    RepoPath, Side, Verdict, Workspace, WorkspaceId,
};
use std::io::Read;
use std::path::Path;
use writer::Writer;

/// How a volume names its trunk and signs its commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JjConfig {
    /// The git branch that is the trunk.
    pub trunk: String,
    /// The domain of an author's email address: login `alice` authors as
    /// `alice <alice@DOMAIN>`.
    pub author_email_domain: String,
    /// The name every commit is committed under: the server's, not a client's.
    pub committer_name: String,
    /// The email address every commit is committed under.
    pub committer_email: String,
    /// Load the repository from disk again after this many operations. A
    /// loaded repository caches without bound, so a long-lived one grows.
    /// Zero never reloads.
    pub reopen_every: usize,
}

impl Default for JjConfig {
    fn default() -> Self {
        Self {
            trunk: "main".to_owned(),
            author_email_domain: "users.noreply.github.com".to_owned(),
            committer_name: "nessie-store".to_owned(),
            committer_email: "nessie-store@localhost".to_owned(),
            reopen_every: 500,
        }
    }
}

/// One git-backed volume. See the crate documentation.
///
/// Dropping it stops the writer thread after the requests already sent.
pub struct JjRepo {
    writer: Writer,
}

impl JjRepo {
    /// Create a volume under `dir`: a bare git repository at `dir/git` and
    /// jj's repository at `dir/jj`. The trunk holds one empty commit.
    ///
    /// # Errors
    ///
    /// [`RepoError::Backend`] if `dir` already holds a volume, or the storage
    /// fails.
    pub fn init(dir: &Path, config: JjConfig) -> Result<Self, RepoError> {
        let writer = Writer::start(dir.to_owned(), config, true)?;
        Ok(Self { writer })
    }

    /// Open the volume under `dir`.
    ///
    /// If the trunk moved in git while the volume was closed, the volume
    /// follows it. That is what completes a landing whose process stopped
    /// between moving the git reference and recording the operation.
    ///
    /// # Errors
    ///
    /// [`RepoError::Backend`] if `dir` holds no volume, `config` names a trunk
    /// the volume does not have, or the storage fails.
    pub fn open(dir: &Path, config: JjConfig) -> Result<Self, RepoError> {
        let writer = Writer::start(dir.to_owned(), config, false)?;
        Ok(Self { writer })
    }
}

impl Repo for JjRepo {
    fn trunk(&self) -> Result<CommitId, RepoError> {
        self.writer
            .call(async |volume| Ok(volume::commit_id(&volume.trunk()?)))
    }

    fn trunk_log(&self, limit: usize) -> Result<Vec<CommitInfo>, RepoError> {
        self.writer
            .call(async move |volume| volume.trunk_log(limit).await)
    }

    fn workspaces(&self) -> Result<Vec<Workspace>, RepoError> {
        self.writer.call(async |volume| volume.workspaces().await)
    }

    fn open_workspace(&self, id: &WorkspaceId) -> Result<Workspace, RepoError> {
        let id = id.clone();
        self.writer
            .call(async move |volume| volume.open_workspace(&id).await)
    }

    fn entry(&self, workspace: &WorkspaceId, path: &RepoPath) -> Result<Entry, RepoError> {
        let (id, path) = (workspace.clone(), path.clone());
        self.writer
            .call(async move |volume| volume.entry(&id, &path).await)
    }

    fn list(&self, workspace: &WorkspaceId, dir: &RepoPath) -> Result<Vec<Entry>, RepoError> {
        let (id, dir) = (workspace.clone(), dir.clone());
        self.writer
            .call(async move |volume| volume.list(&id, &dir).await)
    }

    fn read(
        &self,
        workspace: &WorkspaceId,
        path: &RepoPath,
    ) -> Result<Box<dyn Read + Send>, RepoError> {
        let (id, path) = (workspace.clone(), path.clone());
        self.writer
            .call(async move |volume| volume.read(&id, &path).await)
    }

    fn read_side(
        &self,
        workspace: &WorkspaceId,
        path: &RepoPath,
        side: Side,
    ) -> Result<Box<dyn Read + Send>, RepoError> {
        let (id, path) = (workspace.clone(), path.clone());
        self.writer
            .call(async move |volume| volume.read_side(&id, &path, side).await)
    }

    fn diff(&self, from: Option<&CommitId>, to: &CommitId) -> Result<Vec<Delta>, RepoError> {
        let (from, to) = (from.cloned(), to.clone());
        self.writer
            .call(async move |volume| volume.diff(from.as_ref(), &to).await)
    }

    fn read_at(
        &self,
        commit: &CommitId,
        path: &RepoPath,
    ) -> Result<Box<dyn Read + Send>, RepoError> {
        let (commit, path) = (commit.clone(), path.clone());
        self.writer
            .call(async move |volume| volume.read_at(&commit, &path).await)
    }

    fn apply(&self, workspace: &WorkspaceId, edits: Vec<Edit>) -> Result<Workspace, RepoError> {
        // Content is read here, on the caller's thread, so a slow reader holds
        // up nobody else's request.
        let staged = edit::stage_all(edits)?;
        let id = workspace.clone();
        self.writer
            .call(async move |volume| volume.apply(&id, staged).await)
    }

    fn finish(&self, workspace: &WorkspaceId, description: &str) -> Result<Workspace, RepoError> {
        let (id, description) = (workspace.clone(), description.to_owned());
        self.writer
            .call(async move |volume| volume.finish(&id, &description).await)
    }

    fn rebase(&self, workspace: &WorkspaceId) -> Result<Workspace, RepoError> {
        let id = workspace.clone();
        self.writer
            .call(async move |volume| volume.rebase(&id).await)
    }

    fn land(
        &self,
        workspace: &WorkspaceId,
        expected_trunk: &CommitId,
    ) -> Result<LandOutcome, RepoError> {
        let (id, expected) = (workspace.clone(), expected_trunk.clone());
        self.writer
            .call(async move |volume| volume.land(&id, &expected).await)
    }

    fn reconcile(
        &self,
        workspace: &WorkspaceId,
        expected_trunk: &CommitId,
        verdicts: Vec<(RepoPath, Verdict)>,
        description: &str,
    ) -> Result<LandOutcome, RepoError> {
        let (id, expected, description) = (
            workspace.clone(),
            expected_trunk.clone(),
            description.to_owned(),
        );
        self.writer.call(async move |volume| {
            volume
                .reconcile(&id, &expected, verdicts, &description)
                .await
        })
    }

    fn submit(
        &self,
        workspace: &WorkspaceId,
        base: &CommitId,
        before: Vec<Edit>,
        edits: Vec<Edit>,
        description: &str,
    ) -> Result<Workspace, RepoError> {
        let (before, edits) = (edit::stage_all(before)?, edit::stage_all(edits)?);
        let (id, base, description) = (workspace.clone(), base.clone(), description.to_owned());
        self.writer
            .call(async move |volume| volume.submit(&id, &base, before, edits, &description).await)
    }

    fn operations(&self, limit: usize) -> Result<Vec<Operation>, RepoError> {
        self.writer
            .call(async move |volume| volume.operations(limit).await)
    }

    fn prune(&self, keep: usize) -> Result<Pruned, RepoError> {
        self.writer
            .call(async move |volume| volume.prune(keep).await)
    }
}
