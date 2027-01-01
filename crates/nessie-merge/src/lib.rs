//! The landing loop for a volume.
//!
//! Clients save into their own workspaces and finish changes there. Nothing a
//! client does moves the trunk. This crate is the one place that does: it keeps
//! every workspace rebased on the trunk and lands each finished change, one
//! at a time, so the trunk stays a single line.
//!
//! A change that conflicts with the trunk lands too, in the pass that finds
//! the conflict. It lands first as its author saved it, and then the volume
//! adds one commit with a verdict for each conflicted path:
//!
//! - Both sides hold something: both are kept. The trunk's side keeps the
//!   path, and the incoming side becomes a sibling such as
//!   `plan.conflict-bob-20261231T093512Z.md`.
//! - One side removed the path and the other changed it: the change stays.
//!
//! Every side is then in the trunk's history, and no workspace is left
//! holding a conflict. The one exception is a conflict whose sides the volume
//! cannot name: it is reported and waits.
//!
//! - [`pass`] does one round of that work on a [`Repo`] and reports it.
//! - [`run`] is the loop: it waits for a [`Wake`], runs a pass, and repeats
//!   until the sender is dropped. The caller owns the thread it runs on.
//! - [`Land`] is the landing policy a volume is configured with. Only
//!   [`Land::Trunk`] is implemented. The others parse, so that a configuration
//!   naming them is refused with a clear error and never silently ignored.
//!
//! A workspace whose storage fails does not stop the pass.
//!
//! [`Repo`]: nessie_repo::Repo

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod land;
mod pass;
mod reconcile;
mod run;

pub use land::{Land, MergeError};
pub use pass::{Failure, Landing, Report, pass};
pub use reconcile::Reconciled;
pub use run::{KEEP_OPERATIONS, Wake, run};
