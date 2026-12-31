//! The error type every mount operation returns.

use nessie_repo::{RepoError, RepoPath};
use thiserror::Error;

/// An error from a [`Mount`](crate::Mount) operation.
///
/// The variants are named for the failure, so a file server can map each to
/// the status code its protocol has for it.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// Nothing exists at this path.
    #[error("{0}: not found")]
    NotFound(RepoPath),

    /// Something already exists at this path.
    #[error("{0}: already exists")]
    Exists(RepoPath),

    /// The path, or one of its parents, is not a directory.
    #[error("{0}: not a directory")]
    NotADirectory(RepoPath),

    /// The path is a directory where a file was needed.
    #[error("{0}: is a directory")]
    IsADirectory(RepoPath),

    /// The directory still has entries.
    #[error("{0}: directory not empty")]
    NotEmpty(RepoPath),

    /// The path holds a recorded conflict, so there is nothing to read.
    /// Writing the path replaces the conflict.
    #[error("{0}: conflicted")]
    Conflicted(RepoPath),

    /// The request makes no sense here: an unknown handle, a write through a
    /// read handle, a rename of the root. The string says which.
    #[error("invalid request: {0}")]
    Invalid(String),

    /// The spool directory failed.
    #[error("spool: {0}")]
    Io(#[from] std::io::Error),

    /// The repository failed in a way that is not one of the above.
    #[error(transparent)]
    Repo(RepoError),
}

/// Repository refusals that mean the same thing here keep their meaning, so a
/// caller matches one variant whichever layer noticed.
impl From<RepoError> for Error {
    fn from(error: RepoError) -> Self {
        match error {
            RepoError::NotFound(path) => Self::NotFound(path),
            RepoError::NotADirectory(path) => Self::NotADirectory(path),
            RepoError::Conflicted(path) => Self::Conflicted(path),
            RepoError::InvalidPath(why) => Self::Invalid(why),
            other => Self::Repo(other),
        }
    }
}
