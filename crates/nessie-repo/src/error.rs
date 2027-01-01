//! The error type every repository operation returns.

use crate::ids::CommitId;
use crate::path::{RepoPath, WorkspaceId};
use thiserror::Error;

/// An error from a repository operation.
///
/// A refusal that is part of normal operation, such as a land that lost the
/// race for the trunk, is not an error: see [`LandOutcome`](crate::LandOutcome).
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RepoError {
    /// A path was not a valid repository path. The string says why.
    #[error("invalid path: {0}")]
    InvalidPath(String),

    /// A login or workspace name was not valid. The string says why.
    #[error("invalid name: {0}")]
    InvalidName(String),

    /// The workspace has not been opened on this volume.
    #[error("workspace {0} does not exist")]
    UnknownWorkspace(WorkspaceId),

    /// The volume holds no commit with this id.
    #[error("commit {0} does not exist")]
    UnknownCommit(CommitId),

    /// The workspace holds a change that has not landed, so it cannot take
    /// another.
    #[error("workspace {0} has a change that has not landed")]
    Busy(WorkspaceId),

    /// Nothing exists at this path.
    #[error("{0}: not found")]
    NotFound(RepoPath),

    /// The path names a directory or a symbolic link where a file was needed.
    #[error("{0}: not a file")]
    NotAFile(RepoPath),

    /// The path names a file where a directory was needed.
    #[error("{0}: not a directory")]
    NotADirectory(RepoPath),

    /// The path holds a recorded conflict, so it has no single content to read.
    #[error("{0}: conflicted")]
    Conflicted(RepoPath),

    /// Reading the content supplied with an [`Edit`](crate::Edit) failed.
    #[error("reading content to write: {0}")]
    Io(#[from] std::io::Error),

    /// The implementation's storage failed. The string is its own description.
    #[error("repository backend: {0}")]
    Backend(String),
}
