//! The values a [`Repo`](crate::Repo) takes and returns.

use crate::ids::{ChangeId, CommitId, OperationId};
use crate::path::{RepoPath, WorkspaceId};
use std::fmt;
use std::io::Read;

/// A change and the commit that currently holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRef {
    /// The change. It stays the same when the commit is rewritten.
    pub change: ChangeId,
    /// The commit that is the change's current state.
    pub commit: CommitId,
}

/// A path that holds a recorded conflict, and what each side has there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// The conflicted path.
    pub path: RepoPath,
    /// What each side holds at the path. `None` when the conflict does not
    /// come down to a base, the trunk and one incoming change.
    pub sides: Option<Sides>,
}

/// The three sides of a conflict: what each holds at the conflicted path, or
/// `None` where it has nothing there. A side is never [`EntryKind::Conflict`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sides {
    /// What both changes started from.
    pub base: Option<EntryKind>,
    /// What the trunk commit the workspace sits on holds.
    pub trunk: Option<EntryKind>,
    /// What the workspace's own change holds.
    pub incoming: Option<EntryKind>,
}

impl Sides {
    /// What `side` holds at the conflicted path.
    #[must_use]
    pub fn get(&self, side: Side) -> Option<&EntryKind> {
        match side {
            Side::Base => self.base.as_ref(),
            Side::Trunk => self.trunk.as_ref(),
            Side::Incoming => self.incoming.as_ref(),
        }
    }
}

/// Names one side of a conflict. See [`Sides`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// What both changes started from.
    Base,
    /// The trunk's side.
    Trunk,
    /// The workspace's own side.
    Incoming,
}

/// What to do with one conflicted path. See [`Repo::reconcile`](crate::Repo::reconcile).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The path takes the trunk's side, and what the incoming side holds, if
    /// anything, moves to `sibling`. Both stay in the tree.
    KeepBoth {
        /// Where the incoming side goes. Nothing may be there already.
        sibling: RepoPath,
    },
    /// The path takes the trunk's side.
    TakeTrunk,
    /// The path keeps the incoming side.
    TakeIncoming,
}

/// The state of one workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    /// Whose workspace this is.
    pub id: WorkspaceId,
    /// The trunk commit the workspace's changes sit on.
    pub base: CommitId,
    /// The finished change that has not landed yet, if there is one.
    pub pending: Option<CommitRef>,
    /// The working copy, on top of `pending` if there is one and of `base` if not.
    pub working_copy: CommitRef,
    /// Conflicted paths as the working copy sees them, in path order.
    pub conflicts: Vec<Conflict>,
}

/// One name in a directory, or the answer to a question about one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The last component of the path. Empty for the root.
    pub name: String,
    /// What is there.
    pub kind: EntryKind,
}

/// What a path holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    /// A regular file.
    File {
        /// Its length in bytes.
        size: u64,
        /// Whether it is executable.
        executable: bool,
    },
    /// A symbolic link.
    Symlink {
        /// Where it points, as written.
        target: String,
    },
    /// A directory. Directories exist only as the parents of other entries, so
    /// there is no empty directory.
    Dir,
    /// A recorded conflict. Reading it fails with
    /// [`RepoError::Conflicted`](crate::RepoError::Conflicted).
    Conflict,
}

/// One path that differs between two commits. See [`Repo::diff`](crate::Repo::diff).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delta {
    /// The path of a file, a link or a conflict. Never a directory.
    pub path: RepoPath,
    /// What the later commit holds there, or `None` if it holds nothing, or a
    /// directory. What is in that directory has deltas of its own.
    pub now: Option<EntryKind>,
}

/// One change to a workspace's working copy. See [`Repo::apply`](crate::Repo::apply).
pub enum Edit {
    /// Create or replace a file with the bytes read from `contents`. Parent
    /// directories come into being as needed.
    Write {
        /// The file to write.
        path: RepoPath,
        /// The new content, read to its end.
        contents: Box<dyn Read + Send>,
        /// Whether the file is executable.
        executable: bool,
    },
    /// Create or replace a symbolic link.
    Symlink {
        /// The link to write.
        path: RepoPath,
        /// Where it points. Stored as written and never followed.
        target: String,
    },
    /// Remove what is at `path`. A directory goes with everything under it.
    Remove {
        /// The path to remove.
        path: RepoPath,
    },
    /// Move what is at `from` to `to`, replacing a file or link already there.
    /// A directory moves with everything under it.
    Rename {
        /// The path to move.
        from: RepoPath,
        /// Its new path.
        to: RepoPath,
    },
}

impl fmt::Debug for Edit {
    /// Prints the kind and the paths. The content is a reader and is not shown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Write {
                path, executable, ..
            } => {
                write!(f, "Write({path}, executable={executable})")
            }
            Self::Symlink { path, target } => write!(f, "Symlink({path} -> {target:?})"),
            Self::Remove { path } => write!(f, "Remove({path})"),
            Self::Rename { from, to } => write!(f, "Rename({from} -> {to})"),
        }
    }
}

/// One commit on the trunk. See [`Repo::trunk_log`](crate::Repo::trunk_log).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    /// The commit.
    pub id: CommitId,
    /// The change it landed.
    pub change: ChangeId,
    /// Its parents. One for every commit but the first, which has none.
    pub parents: Vec<CommitId>,
    /// The login that made the change. Empty for a commit the volume made itself.
    pub author: String,
    /// The description it was finished with.
    pub description: String,
}

/// What [`Repo::land`](crate::Repo::land) did. Only `Landed` moves the trunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandOutcome {
    /// The trunk moved forward to the workspace's pending change.
    Landed {
        /// The trunk now. It is the pending change's commit, unchanged.
        trunk: CommitId,
    },
    /// The workspace has no pending change.
    NothingToLand,
    /// The trunk is not where the caller expected. Read it again and retry.
    TrunkMoved {
        /// Where the trunk is.
        trunk: CommitId,
    },
    /// The workspace does not sit on the current trunk. Rebase it first.
    NotFastForward,
    /// The pending change holds a conflict. The trunk never takes one.
    ///
    /// From [`Repo::reconcile`](crate::Repo::reconcile): a conflict could not
    /// be settled. It has no verdict, its sides are not known, or the working
    /// copy has saved over it since.
    Conflicted,
}

/// One entry in the operation log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation {
    /// The operation.
    pub id: OperationId,
    /// What it did, for a person to read.
    pub description: String,
}

/// What [`Repo::prune`](crate::Repo::prune) did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pruned {
    /// How many operations were forgotten.
    pub operations: usize,
}

/// The description of a change that nobody described: a count, a blank line,
/// then one path per line, at most 40, then how many more there are.
#[must_use]
pub fn describe<'a>(paths: impl ExactSizeIterator<Item = &'a RepoPath>) -> String {
    const LISTED: usize = 40;
    let count = paths.len();
    // A blank line after the count, so git reads the count alone as the subject.
    let mut out = format!("{count} file(s) changed\n");
    for path in paths.take(LISTED) {
        out.push('\n');
        out.push_str(path.as_str());
    }
    if count > LISTED {
        out.push_str(&format!("\n... and {} more", count - LISTED));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(n: usize) -> String {
        let name = |i| format!("f{i:03}").parse().expect("valid path");
        let paths: Vec<RepoPath> = (0..n).map(name).collect();
        describe(paths.iter())
    }

    #[test]
    fn a_description_counts_then_lists() {
        assert_eq!(text(2), "2 file(s) changed\n\nf000\nf001");
    }

    #[test]
    fn a_long_description_stops_at_forty_paths() {
        let text = text(43);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 43);
        assert_eq!(lines[0], "43 file(s) changed");
        assert_eq!((lines[1], lines[41]), ("", "f039"));
        assert_eq!(lines[42], "... and 3 more");
    }
}
