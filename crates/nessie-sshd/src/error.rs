//! The error type of the crate.

use thiserror::Error;

/// An error from starting or running the server, or from a [`KeySource`](crate::KeySource).
///
/// What a client did wrong is never an error here: it is answered on the wire
/// and logged.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// The configuration cannot be served. The string says what is wrong.
    #[error("invalid configuration: {0}")]
    Config(String),

    /// The listening socket or a file under the data directory failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// The published trees of a volume could not be opened.
    #[error("the published trees: {0}")]
    Trees(#[from] nessie_tree::Error),

    /// The host key file could not be written, or does not hold a private key.
    #[error("host key: {0}")]
    HostKey(String),

    /// A key source could not say what a login's keys are. The string says why.
    #[error("key source: {0}")]
    KeySource(String),
}
