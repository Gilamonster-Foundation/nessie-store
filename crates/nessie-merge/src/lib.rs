//! The landing loop for a volume.
//!
//! Clients save into their own workspaces and finish changes there. Nothing a
//! client does moves the trunk. This crate is the one place that does: it keeps
//! every workspace rebased on the trunk and lands each finished change that is
//! clean, one at a time, so the trunk stays a single line.
//!
//! - [`pass`] does one round of that work on a [`Repo`] and reports it.
//! - [`run`] is the loop: it waits for a [`Wake`], runs a pass, and repeats
//!   until the sender is dropped. The caller owns the thread it runs on.
//! - [`Land`] is the landing policy a volume is configured with. Only
//!   [`Land::Trunk`] is implemented. The others parse, so that a configuration
//!   naming them is refused with a clear error and never silently ignored.
//!
//! A conflicted change is reported and left where it is. It does not stop the
//! pass, and neither does a workspace whose storage fails.
//!
//! [`Repo`]: nessie_repo::Repo

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod land;
mod pass;
mod run;

pub use land::{Land, MergeError};
pub use pass::{Failure, Landing, Report, pass};
pub use run::{KEEP_OPERATIONS, Wake, run};
