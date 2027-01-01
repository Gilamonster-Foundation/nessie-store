//! The loop: wait to be woken, run a pass, repeat.

use crate::pass::{Report, pass};
use nessie_repo::{Repo, WorkspaceId};
use std::sync::mpsc::Receiver;
use std::time::SystemTime;

/// How many operations [`Wake::Maintain`] keeps in the log.
pub const KEEP_OPERATIONS: usize = 1000;

/// Why the loop should look at the volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wake {
    /// This workspace finished a change. It is served first.
    Finished(WorkspaceId),
    /// Something else moved. Run a pass with no workspace preferred.
    Changed,
    /// Prune the operation log down to [`KEEP_OPERATIONS`] and reclaim storage.
    Maintain,
}

/// Serve `repo` until every sender of `wake` is dropped.
///
/// Each wake-up runs one [`pass`]. Wake-ups that queued while a pass ran are
/// taken together, so a burst of finishes costs one pass and keeps its order.
/// `flush` is handed to every pass: see [`pass`]. `observe` is called with
/// every report that is not quiet. Failures are also logged through
/// `tracing`, and never end the loop.
///
/// This blocks. Run it on a thread of its own.
pub fn run(
    repo: &dyn Repo,
    wake: &Receiver<Wake>,
    flush: impl Fn(&WorkspaceId),
    mut observe: impl FnMut(&Report),
) {
    while let Ok(first) = wake.recv() {
        let mut finished = Vec::new();
        let mut maintain = false;
        for wake in std::iter::once(first).chain(wake.try_iter()) {
            match wake {
                Wake::Finished(id) if !finished.contains(&id) => finished.push(id),
                Wake::Finished(_) | Wake::Changed => {}
                Wake::Maintain => maintain = true,
            }
        }
        match pass(repo, &finished, SystemTime::now(), &flush) {
            Ok(report) => {
                for failure in &report.failed {
                    tracing::error!(workspace = %failure.workspace, error = %failure.error, "merge pass skipped a workspace");
                }
                if !report.is_quiet() {
                    observe(&report);
                }
            }
            Err(error) => tracing::error!(%error, "merge pass could not read the volume"),
        }
        if maintain {
            match repo.prune(KEEP_OPERATIONS) {
                Ok(pruned) => {
                    tracing::info!(operations = pruned.operations, "pruned the operation log")
                }
                Err(error) => tracing::error!(%error, "pruning the operation log failed"),
            }
        }
    }
}
