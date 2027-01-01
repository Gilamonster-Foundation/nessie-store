//! The content-addressed tree of a volume's trunk.
//!
//! A volume's history lives in git, where a file is named by git's hash of it.
//! A client that keeps its own copy wants something else: one id for the whole
//! tree, parts it can fetch and check one by one, and nothing fetched twice.
//! This crate publishes that beside the git history.
//!
//! # The shape
//!
//! The tree is [`content_addressable::structures::dir_tree`]: a [`DirNode`] per
//! directory, naming each file by the BLAKE3 id of its bytes. Its **root** is
//! the id of a [`Link`] to the top directory, so the root of a volume equals
//! the root of the same files snapshotted from a disk. The nodes and the file
//! contents are blobs in one [`DiskCas`](nessie_cas_disk::DiskCas), and nothing
//! in it is ever removed.
//!
//! A root is not a name to keep. The bytes of a node are not frozen, so a later
//! version may give the same files another root. The commit id stays the
//! durable name, and [`Trees`] maps one to the other.
//!
//! # Publishing
//!
//! [`Trees::publish`] brings the tree up to the trunk. It starts from the
//! newest trunk commit already published and applies what
//! [`Repo::diff`](nessie_repo::Repo::diff) says has changed since, so the cost
//! grows with the change, not with the volume. [`apply`] is that step on its
//! own, for a client that makes a tree from its own edits. [`diff`] is the
//! other way around.
//!
//! # Taking changes
//!
//! A client that worked on its own copy sends a [`Change`]: the trunk commit it
//! started from, and the tree it made. [`Trees::submit`] turns that into edits
//! and has the volume combine them with its trunk. The id of a change that
//! landed is in the description of its commit, and nowhere else, so what the
//! server says it took can never differ from what it holds.
//!
//! [`DirNode`]: content_addressable::structures::dir_tree::DirNode
//! [`Link`]: content_addressable::structures::dir_tree::Link

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod apply;
mod diff;
mod nodes;
mod publish;
mod submit;
pub mod wire;

pub use apply::apply;
pub use diff::{MAX_DEPTH, diff};
pub use nodes::{Nodes, digest};
pub use publish::{Published, Trees};
pub use submit::{Change, Refused};

use content_addressable::store::StoreError;
use content_addressable::structures::dir_tree::DirTreeError;
use nessie_backend_core::BackendError;
use nessie_repo::{RepoError, RepoPath};

/// An error from publishing or changing a tree.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The volume's history failed.
    #[error(transparent)]
    Repo(#[from] RepoError),
    /// The blob store failed.
    #[error(transparent)]
    Blobs(#[from] BackendError),
    /// A tree node could not be read or stored.
    #[error(transparent)]
    Node(#[from] StoreError),
    /// A tree would break a rule of its format, such as one about names.
    #[error(transparent)]
    Tree(#[from] DirTreeError),
    /// The id names a file or a link where a directory was needed.
    #[error("the root {0} is not a directory")]
    NotADirectory(String),
    /// A trunk commit holds a conflict, which the contract rules out.
    #[error("{0}: a trunk commit cannot hold a conflict")]
    Conflicted(RepoPath),
    /// Two trees differ in more than is looked at, or are too deep.
    #[error("the tree is too deep, or differs in too much")]
    TooLarge,
    /// A change was not taken.
    #[error(transparent)]
    Refused(#[from] Refused),
    /// The record of published commits could not be read or written.
    #[error("the record of published trees: {0}")]
    Io(#[from] std::io::Error),
}
