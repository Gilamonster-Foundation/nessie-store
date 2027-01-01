//! The [`Repo`] trait: one volume's history, as its callers see it.

use crate::error::RepoError;
use crate::ids::CommitId;
use crate::path::{RepoPath, WorkspaceId};
use crate::types::{
    CommitInfo, Delta, Edit, Entry, LandOutcome, Operation, Pruned, Side, Verdict, Workspace,
};
use std::io::Read;

/// One volume: its trunk, its workspaces and its operation log.
///
/// The crate documentation describes the model. Three rules hold for every
/// method:
///
/// - **Serialized.** Calls from many threads behave as if they ran one at a time.
/// - **All or nothing.** A call that returns an error changed nothing.
/// - **No-ops are silent.** A call that changes nothing adds no operation and
///   leaves every id as it was.
///
/// How a volume is created or opened belongs to each implementation.
///
/// # Examples
///
/// The trait is object-safe, so a server holds a volume as a trait object:
///
/// ```
/// use std::sync::Arc;
/// use nessie_repo::Repo;
///
/// fn serve(_volume: Arc<dyn Repo>) { /* ... */ }
/// ```
pub trait Repo: Send + Sync {
    /// The commit the trunk points at.
    ///
    /// # Errors
    ///
    /// [`RepoError::Backend`] if the storage fails. Every method can return it,
    /// so the sections below list only what else can go wrong.
    fn trunk(&self) -> Result<CommitId, RepoError>;

    /// The trunk's history, newest first, at most `limit` commits. Each commit's
    /// single parent is the next one in the list. The first commit of the
    /// volume has no parent.
    ///
    /// # Errors
    ///
    /// Only [`RepoError::Backend`].
    fn trunk_log(&self, limit: usize) -> Result<Vec<CommitInfo>, RepoError>;

    /// Every workspace on the volume, ordered by id.
    ///
    /// # Errors
    ///
    /// Only [`RepoError::Backend`].
    fn workspaces(&self) -> Result<Vec<Workspace>, RepoError>;

    /// Create the workspace, or resume it if it exists, and return its state.
    ///
    /// A new workspace sits on the current trunk with an empty working copy and
    /// nothing pending. Resuming changes nothing.
    ///
    /// # Errors
    ///
    /// Only [`RepoError::Backend`].
    fn open_workspace(&self, id: &WorkspaceId) -> Result<Workspace, RepoError>;

    /// What `path` holds in the workspace's working copy. The root is a
    /// directory.
    ///
    /// # Errors
    ///
    /// [`RepoError::UnknownWorkspace`], or [`RepoError::NotFound`] if nothing is
    /// there.
    fn entry(&self, workspace: &WorkspaceId, path: &RepoPath) -> Result<Entry, RepoError>;

    /// The entries of directory `dir` in the workspace's working copy, ordered
    /// by name.
    ///
    /// # Errors
    ///
    /// [`RepoError::UnknownWorkspace`], [`RepoError::NotFound`] if nothing is at
    /// `dir`, or [`RepoError::NotADirectory`] if it is not a directory.
    fn list(&self, workspace: &WorkspaceId, dir: &RepoPath) -> Result<Vec<Entry>, RepoError>;

    /// Open the file at `path` in the workspace's working copy for reading.
    ///
    /// The reader is a snapshot: later edits do not change what it returns.
    ///
    /// # Errors
    ///
    /// [`RepoError::UnknownWorkspace`], [`RepoError::NotFound`],
    /// [`RepoError::NotAFile`] for a directory or a link, or
    /// [`RepoError::Conflicted`] for a conflicted path.
    fn read(
        &self,
        workspace: &WorkspaceId,
        path: &RepoPath,
    ) -> Result<Box<dyn Read + Send>, RepoError>;

    /// Open one side of the conflict at `path` in the workspace's working copy
    /// for reading. See [`Sides`](crate::Sides) for what each side is.
    ///
    /// The reader is a snapshot, as [`read`](Self::read)'s is.
    ///
    /// # Errors
    ///
    /// [`RepoError::UnknownWorkspace`]. [`RepoError::NotFound`] if `path` holds
    /// no conflict, the conflict's sides are not known, or that side has
    /// nothing there. [`RepoError::NotAFile`] if that side holds a directory
    /// or a link.
    fn read_side(
        &self,
        workspace: &WorkspaceId,
        path: &RepoPath,
        side: Side,
    ) -> Result<Box<dyn Read + Send>, RepoError>;

    /// The paths where commit `to` differs from commit `from`, in path order.
    /// Without a `from`, everything `to` holds.
    ///
    /// A file differs if its content or its executable bit does. A rename is
    /// two deltas: the old path, now nothing, and the new one. Only files,
    /// links and conflicts are reported, because a directory is no more than
    /// what is in it. The cost grows with what differs, not with the tree.
    ///
    /// Any commit the volume still holds can be named, on the trunk or in a
    /// workspace. [`prune`](Self::prune) drops those that nothing leads to.
    ///
    /// # Errors
    ///
    /// [`RepoError::UnknownCommit`].
    fn diff(&self, from: Option<&CommitId>, to: &CommitId) -> Result<Vec<Delta>, RepoError>;

    /// Open the file at `path` in `commit` for reading.
    ///
    /// # Errors
    ///
    /// [`RepoError::UnknownCommit`], and otherwise as [`read`](Self::read).
    fn read_at(
        &self,
        commit: &CommitId,
        path: &RepoPath,
    ) -> Result<Box<dyn Read + Send>, RepoError>;

    /// Apply `edits`, in order, to the workspace's working copy, as one
    /// operation. The working copy keeps its change id and gets a new commit id.
    ///
    /// Writing a file, a link or a removal over a conflicted path clears that
    /// conflict in the working copy. If the edits leave the content as it was,
    /// nothing changes.
    ///
    /// # Errors
    ///
    /// [`RepoError::UnknownWorkspace`]. [`RepoError::NotAFile`] when a write
    /// names a directory, or a rename's target is one. [`RepoError::NotADirectory`]
    /// when a path lies under a file, or a directory is renamed onto a file.
    /// [`RepoError::NotFound`] when a removal or a rename names nothing.
    /// [`RepoError::InvalidPath`] when an edit names the root, or a rename
    /// moves a directory into itself. [`RepoError::Io`] when reading a write's
    /// content fails.
    fn apply(&self, workspace: &WorkspaceId, edits: Vec<Edit>) -> Result<Workspace, RepoError>;

    /// Seal the working copy as the workspace's pending change, described by
    /// `description`, and start a new, empty working copy on top of it.
    ///
    /// If a pending change is already waiting, the working copy is folded into
    /// it: the pending change keeps its change id, takes the working copy's
    /// content and the new description. This is how a conflict is resolved.
    /// If the working copy holds no change, nothing happens.
    ///
    /// # Errors
    ///
    /// [`RepoError::UnknownWorkspace`].
    fn finish(&self, workspace: &WorkspaceId, description: &str) -> Result<Workspace, RepoError>;

    /// Move the workspace onto the current trunk, keeping its changes.
    ///
    /// This succeeds even when the changes do not combine with the trunk's: the
    /// affected paths become conflicts, listed in the returned state. How finely
    /// two edits to one file are combined is up to the implementation. Two
    /// different replacements of a whole file always conflict. If the
    /// workspace already sits on the trunk, nothing happens.
    ///
    /// # Errors
    ///
    /// [`RepoError::UnknownWorkspace`].
    fn rebase(&self, workspace: &WorkspaceId) -> Result<Workspace, RepoError>;

    /// Move the trunk forward to the workspace's pending change.
    ///
    /// The trunk moves only if it is still at `expected_trunk`, the workspace
    /// sits on it, and the pending change holds no conflict. Every other case
    /// is a [`LandOutcome`] that says why not, and changes nothing. After a
    /// landing the workspace has nothing pending and sits on the new trunk.
    ///
    /// # Errors
    ///
    /// [`RepoError::UnknownWorkspace`].
    fn land(
        &self,
        workspace: &WorkspaceId,
        expected_trunk: &CommitId,
    ) -> Result<LandOutcome, RepoError>;

    /// Land the workspace's pending change although it holds conflicts,
    /// together with one commit that settles them, in a single move of the
    /// trunk.
    ///
    /// The pending change lands as its author saved it: at every conflicted
    /// path it takes the incoming side, and it keeps its change id, its author
    /// and its description. On top of it the volume makes one commit of its
    /// own, described by `description`, that applies `verdicts`, one for each
    /// conflicted path. The trunk moves to that commit. If no verdict changes
    /// anything, there is no second commit and the trunk moves to the pending
    /// change alone. Every side of every conflict is then in the trunk's
    /// history, whatever the verdicts were.
    ///
    /// The trunk moves under the same checks as in [`land`](Self::land), and
    /// only if every conflict in the pending change can be settled: it has a
    /// verdict, its [`Sides`](crate::Sides) are known, and the working copy
    /// has not saved over it. Every other case is a [`LandOutcome`] that says
    /// why not, and changes nothing. A verdict for a path that holds no
    /// conflict in the pending change is ignored, so a caller may pass one for
    /// every conflict the working copy shows. A pending change with no
    /// conflict lands as `land` lands it. Afterwards the workspace has nothing pending, sits
    /// on the new trunk, and keeps what its working copy saved elsewhere.
    ///
    /// # Errors
    ///
    /// [`RepoError::UnknownWorkspace`]. [`RepoError::InvalidPath`] when a
    /// sibling is the root or is taken, and [`RepoError::NotADirectory`] when
    /// it lies under a file. An error changes nothing.
    fn reconcile(
        &self,
        workspace: &WorkspaceId,
        expected_trunk: &CommitId,
        verdicts: Vec<(RepoPath, Verdict)>,
        description: &str,
    ) -> Result<LandOutcome, RepoError>;

    /// Take a change that was made away from the volume, and leave it as the
    /// workspace's pending change on the current trunk.
    ///
    /// Its author worked on their own copy: the trunk commit `base`, with the
    /// edits `before` already made to it. The change is `edits`, made on top of
    /// that. `before` is what its author had already submitted from the same
    /// base. It is not part of the change, and only says what its author saw.
    ///
    /// The change is combined with the trunk as [`rebase`](Self::rebase)
    /// combines one, from what its author saw and not from what the trunk holds
    /// by now. So a path that has changed on the trunk since is a conflict, and
    /// nothing newer is overwritten. The change is described by `description`,
    /// and is pending even if the trunk already holds all of it.
    ///
    /// # Errors
    ///
    /// [`RepoError::UnknownWorkspace`], [`RepoError::UnknownCommit`].
    /// [`RepoError::Busy`] if the workspace has a pending change, or saves in
    /// its working copy. Otherwise as [`apply`](Self::apply).
    fn submit(
        &self,
        workspace: &WorkspaceId,
        base: &CommitId,
        before: Vec<Edit>,
        edits: Vec<Edit>,
        description: &str,
    ) -> Result<Workspace, RepoError>;

    /// The operation log, newest first, at most `limit` entries.
    ///
    /// # Errors
    ///
    /// Only [`RepoError::Backend`].
    fn operations(&self, limit: usize) -> Result<Vec<Operation>, RepoError>;

    /// Forget all but the newest `keep` operations, then reclaim storage that
    /// nothing refers to any more.
    ///
    /// The trunk, its history, and every workspace with its content are kept.
    /// When operations are forgotten, one new operation records how many, so the
    /// log never shrinks without a trace. With `keep` or fewer operations in
    /// the log, nothing is forgotten and nothing is recorded.
    ///
    /// # Errors
    ///
    /// Only [`RepoError::Backend`].
    fn prune(&self, keep: usize) -> Result<Pruned, RepoError>;
}
