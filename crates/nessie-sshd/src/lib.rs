//! An SSH server over the workspaces of `nessie-store` volumes: SFTP, and the
//! few commands of a client that keeps its own copy of a volume.
//!
//! A client logs in with a public key and sees a file system: `/` lists the
//! volumes its login has a role on, and `/<volume>/...` is that login's
//! workspace of the volume, served through a [`nessie_workspace::Mount`].
//!
//! The commands of [`nessie_tree::wire`] read the trunk of a volume as a
//! content-addressed tree. Nothing else is offered. A shell, any other command,
//! a forwarded port and every subsystem but `sftp` get a refusal.
//!
//! # Logins
//!
//! The SSH user name is the login. A login that is not in [`Config::allow`]
//! is refused before anything else happens. For the others, the offered key
//! must be one of the login's keys, which a [`KeySource`] supplies as
//! `authorized_keys` text ([`GitHubKeys`] asks GitHub). The text is cached
//! under the data directory, so a source that is down locks nobody out.
//!
//! # Workspaces
//!
//! A login has one workspace per volume, named `default`, shared by all its
//! connections. Its mount lives as long as the server, so a reconnect carries
//! on where the last connection stopped. [`Server::run`] ticks every mount,
//! which is what flushes saved files to the repository and finishes a change
//! after a quiet period, and reports each finished change through
//! [`Volume::finished`].
//!
//! # Data directory
//!
//! - `ssh_host_ed25519_key`: the host key, made on first start.
//! - `keys/<login>`: the cached keys of a login.
//! - `spool/<volume>/<login>/default`: the spool of a mount.
//! - `trees/<volume>`: the trees published for the volume's clients. The first
//!   request for one stores every file of the trunk there.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod attrs;
mod commands;
mod config;
mod error;
mod keys;
mod login;
mod mounts;
mod paths;
mod server;
mod session;
mod sftp;

pub use config::{Config, Role, Volume};
pub use error::Error;
pub use keys::{GitHubKeys, KeySource};
pub use server::{Flusher, Server};
