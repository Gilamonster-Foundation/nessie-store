//! What a client and a server say to each other about a tree.
//!
//! Each request is one command on an SSH connection, so the login, the
//! encryption and the key are SSH's. Both halves use these types.
//!
//! ```text
//! ssh HOST nefs/1 root VOLUME trunk      the trunk commit and its root
//! ssh HOST nefs/1 get VOLUME < IDS       the bytes each id names
//! ssh HOST nefs/1 have VOLUME < IDS      which of them the server lacks
//! ssh HOST nefs/1 put VOLUME < PARTS     store nodes and contents
//! ssh HOST nefs/1 submit VOLUME WORKSPACE CHANGE
//!                                        take a change that is stored
//! ssh HOST nefs/1 status VOLUME WORKSPACE < IDS
//!                                        which of these changes have landed
//! ```
//!
//! The number after `nefs/` is [`VERSION`]. A server refuses a version it does
//! not speak. The messages of a version do not change, except that an answer may
//! get another field and [`Code`] another kind, and a client ignores a field it
//! does not know. Anything else is a new version. A [`Change`](crate::Change) and
//! the nodes of a tree are named by their bytes, so they never get a field.
//!
//! An answer starts with one line of JSON, a [`Reply`]. A refusal says why in
//! `error`, and the command then exits with status 1. After a `get` the line
//! is followed by one [`Part`] per id, in the order they were asked for: a
//! line of JSON and, if the server has the content, exactly `size` bytes.
//!
//! A list of ids goes to the command's input, one to a line, at most
//! [`MAX_LIST`] bytes of it. The server reads the whole list before it answers,
//! so a client may write all of it and then read.
//!
//! # Sending a change
//!
//! A client makes a [`Change`](crate::Change), asks `have` for the change, the
//! nodes and the contents that are new, sends with `put` those the server
//! lacks, and then names the change in `submit`. A connection that drops on the
//! way commits nothing, and the next `have` says what is left to send. A
//! `submit` may be repeated: a change is taken once. `put` takes [`Part`]s as
//! `get` sends them. `WORKSPACE` names the client's own copy, such as
//! `laptop`, and not `default`, which is the login's workspace over SFTP.
//!
//! [`Code::Busy`] means the change before this one has not landed yet. Landing
//! takes moments, so the client waits a little and sends the same again.
//!
//! Nothing that arrives is trusted: whoever receives a part checks it against
//! its id. An answer that stops short is an error, whatever its status.

use content_addressable::{ClassifiedCid, ContentId};
use nessie_repo::CommitId;
use serde::{Deserialize, Serialize};

/// The id of a tree node or of a file's content.
pub type Id = ClassifiedCid;

/// The version of the contract.
pub const VERSION: u32 = 1;

/// The most bytes a list of ids may take, which is about 17,000 ids.
pub const MAX_LIST: u64 = 1024 * 1024;

/// The first line of every answer. Exactly one of `ok` and `error` is there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply<T> {
    /// The [`VERSION`] the server answered in.
    pub nefs: u32,
    /// The answer.
    #[serde(default = "none", skip_serializing_if = "Option::is_none")]
    pub ok: Option<T>,
    /// Why there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Refusal>,
}

fn none<T>() -> Option<T> {
    None
}

/// Why a request was refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// What kind of refusal it is, for a program.
    pub code: Code,
    /// The same for a person.
    pub message: String,
}

/// The kinds of refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Code {
    /// The server does not speak this version.
    Version,
    /// The request is not one of the contract, or is not well formed.
    Request,
    /// The volume does not exist, or the login has no role on it.
    Volume,
    /// The login may look at the volume and not change it.
    Role,
    /// The server lacks a part of the change. `have` says which.
    Missing,
    /// The change was made from a commit the server cannot start from. The
    /// client must take the trunk again.
    Base,
    /// The change before this one has not landed, or was made from another
    /// commit.
    Previous,
    /// An earlier change has yet to land. Send the same again in a moment.
    Busy,
    /// The server failed. The same request may work later.
    Server,
    /// One that a later release added.
    #[serde(other)]
    Other,
}

/// The answer to `root`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Root {
    /// The trunk commit, as text. This is the name to keep.
    pub commit: String,
    /// The root of its tree.
    pub root: ContentId,
}

impl Root {
    /// The answer for a commit.
    #[must_use]
    pub fn new(commit: &CommitId, root: ContentId) -> Self {
        Self {
            commit: commit.to_string(),
            root,
        }
    }
}

/// The answer to `get`, which the parts follow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parts {
    /// How many parts follow: one for each id asked for.
    pub parts: usize,
}

/// The line before the bytes of one node or content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    /// The id.
    pub id: Id,
    /// How many bytes follow the line. Absent if there is no such content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// The answer to `have`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Missing {
    /// The ids asked about that the server has nothing for.
    pub missing: Vec<Id>,
}

/// The answer to `put`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    /// How many parts are stored: all that were sent.
    pub stored: usize,
}

/// The answer to `submit`: the change is the server's now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accepted {
    /// The trunk commit it landed as, if it has landed already.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed: Option<String>,
}

/// The answer to `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// The trunk commit.
    pub commit: String,
    /// Whether the workspace has a change that was taken and has not landed.
    pub pending: bool,
    /// The changes asked about that have landed.
    pub landed: Vec<Landed>,
}

/// One change that landed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landed {
    /// The change.
    pub change: ContentId,
    /// The trunk commit it landed as. Where it met a conflict, the volume's own
    /// commit that settles it comes after this one.
    pub commit: String,
}

/// The BLAKE3 hash in an id of a node or of a content, the two kinds of id a
/// tree holds. `None` for any other kind.
#[must_use]
pub fn hash(id: &Id) -> Option<[u8; 32]> {
    id.as_content()
        .map(ContentId::digest_bytes)
        .or_else(|| id.as_raw().map(|raw| raw.digest_bytes()))
}
