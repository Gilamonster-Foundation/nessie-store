//! The repository contract for a `nessie-store` volume.
//!
//! A volume here is a tree of files with history. Many clients work on it at
//! once, each in its own **workspace**, and a single line of history, the
//! **trunk**, collects their finished work. This crate is the contract between
//! the layers that serve files and run the merge loop and the implementations
//! that store the history. It holds **types and one trait, no implementation**.
//!
//! # The model
//!
//! - The **trunk** is a linear chain of commits. It only ever moves forward, one
//!   landed change at a time, and never holds a conflict.
//! - A **workspace** belongs to one login. It sits on a trunk commit (its base)
//!   and holds a **working copy**: a commit that is rewritten in place as files
//!   are saved, so there is no unsaved state the repository does not know about.
//! - [`Repo::finish`] seals the working copy as a **pending** change and starts
//!   a new, empty working copy on top of it. A workspace holds at most one
//!   pending change. Finishing again before it lands folds the new work into it.
//! - [`Repo::rebase`] moves a workspace onto the current trunk. It always
//!   succeeds. Where both sides changed a path in ways that do not combine, the
//!   rebased commit **records a conflict** at that path and is still a commit.
//!   The conflict keeps what each of its [`Sides`] held, and
//!   [`Repo::read_side`] reads one of them.
//! - [`Repo::land`] moves the trunk forward to a workspace's pending change, by
//!   compare-and-swap and only as a fast-forward. A conflicted change is refused,
//!   which blocks nobody else. Saving a clean file over a conflicted path and
//!   finishing again clears it.
//! - [`Repo::reconcile`] lands a conflicted change all the same: first as its
//!   author saved it, then one commit by the volume that applies a
//!   [`Verdict`] to each conflicted path. Both reach the trunk in one move, so
//!   every side of the conflict is in the trunk's history.
//! - [`Repo::diff`] and [`Repo::read_at`] look at commits, not at a workspace:
//!   what differs between two of them, and what a file held in one.
//! - Every call that changes the repository is one entry in the **operation
//!   log**. A call that changes nothing records nothing.
//!
//! # Identifiers
//!
//! [`CommitId`], [`ChangeId`] and [`OperationId`] are opaque: the implementation
//! mints them and callers only compare, store and print them. A [`CommitId`]
//! names one immutable state and changes whenever that state is rewritten. A
//! [`ChangeId`] names a piece of work through every rewrite, so work in flight
//! is cited by change id and landed work by commit id.
//!
//! # Calling it
//!
//! [`Repo`] is object-safe, `Send + Sync`, and synchronous. An implementation
//! serializes its callers, so calls from many threads behave as if they ran one
//! at a time. Call it from async code through a blocking task.
//!
//! Every implementation must pass the `nessie-repo-conformance` suite.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod error;
mod ids;
mod path;
mod repo;
mod types;

pub use error::RepoError;
pub use ids::{ChangeId, CommitId, OperationId};
pub use path::{RepoPath, WorkspaceId};
pub use repo::Repo;
pub use types::{
    CommitInfo, CommitRef, Conflict, Delta, Edit, Entry, EntryKind, LandOutcome, Operation, Pruned,
    Side, Sides, Verdict, Workspace, describe,
};
