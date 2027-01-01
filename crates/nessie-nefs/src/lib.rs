//! A volume on the user's own machine, for work that must not depend on a
//! network: as a plain folder ([`Copy`](struct@Copy)) or as a mounted drive ([`Drive`]).
//!
//! Both keep a journal of the trees, the contents and the changes that
//! wait, and send and fetch the same way. A drive fetches a content when it is
//! first read, and [`serve`] shows it to the system over NFS.
//!
//! [`Copy::create`] fetches a volume into an empty folder. From then on the
//! files are ordinary files: reading, listing and saving never touch the
//! network. [`Copy::sync`] does, when there is one. One pass
//!
//! 1. **captures** what changed in the folder since the last pass, as one
//!    change, with a copy of every new content in the local store,
//! 2. **sends** the changes that wait, oldest first, and
//! 3. once the server has landed all of them, **fetches** the trunk and brings
//!    the folder up to it.
//!
//! # What holds
//!
//! - **Nothing saved is lost.** A captured content stays in the local store
//!   until the change that holds it has landed.
//! - **Nothing newer is overwritten.** A file is replaced only while it is what
//!   the last pass left there. Anything else is a change of the user's, and is
//!   sent first.
//! - **The folder never reconciles.** Each change says which trunk commit it was
//!   made from. When two people changed one file, the server keeps both, and the
//!   second arrives here with the next fetch.
//! - **Every byte that arrives is checked** against the id it was asked for.
//! - **A pass can stop anywhere** and the next one carries on.
//!
//! # On disk
//!
//! Everything the copy needs to know is in `.nefs-local` at the top of the
//! folder, which is never sent. Without it the folder is only files.
//!
//! This needs Unix file semantics, and the `ssh` program for the network.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod copy;
mod drive;
mod fetch;
mod files;
mod journal;
mod nfs;
mod remote;
mod scan;
mod state;
mod view;

pub use copy::{Copy, Kept, Report, Status};
pub use drive::{Drive, pin};
pub use nfs::{Served, serve};
pub use remote::Remote;

use nessie_backend_core::BackendError;
use nessie_tree::wire::Refusal;
use std::path::PathBuf;

/// An error from a copy.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The server could not be reached, or the connection broke. Trying again
    /// later is all there is to do, and nothing is lost by waiting.
    #[error("no connection: {0}")]
    Unreachable(String),
    /// The server answered no.
    #[error("the server refused: {}", .0.message)]
    Refused(Refusal),
    /// The server sent something that is not in the contract, or bytes that do
    /// not match their id.
    #[error("the server's answer makes no sense: {0}")]
    Answer(String),
    /// Another program is syncing this folder now.
    #[error("another nefs is at work in {0}")]
    InUse(PathBuf),
    /// The folder is not a copy, or a name cannot be used. The string says why.
    #[error("{0}")]
    Invalid(String),
    /// The local store failed.
    #[error("the local store: {0}")]
    Store(#[from] BackendError),
    /// A tree could not be read or made.
    #[error(transparent)]
    Tree(#[from] nessie_tree::Error),
    /// The mounted view failed.
    #[error(transparent)]
    Mount(#[from] nessie_workspace::Error),
    /// A file of the copy could not be read or written.
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl From<content_addressable::store::StoreError> for Error {
    fn from(e: content_addressable::store::StoreError) -> Self {
        Self::Tree(e.into())
    }
}
