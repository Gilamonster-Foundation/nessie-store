//! One round of the merge loop.

use crate::reconcile::{self, Reconciled};
use nessie_repo::{CommitId, LandOutcome, Repo, RepoError, Workspace, WorkspaceId};
use std::time::SystemTime;

/// One change that reached the trunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landing {
    /// The workspace it came from.
    pub workspace: WorkspaceId,
    /// The trunk after it landed, which is the landed commit.
    pub trunk: CommitId,
}

/// A workspace the pass could not serve because its storage failed.
#[derive(Debug)]
pub struct Failure {
    /// The workspace.
    pub workspace: WorkspaceId,
    /// What went wrong.
    pub error: RepoError,
}

/// What one [`pass`] did.
#[derive(Debug, Default)]
pub struct Report {
    /// Changes that landed, in the order they landed.
    pub landed: Vec<Landing>,
    /// Changes that held a conflict and landed all the same, with the verdict
    /// each conflicted path got. Each is in `landed` too.
    pub reconciled: Vec<Reconciled>,
    /// Workspaces whose pending change holds a conflict the pass could not
    /// settle. It waits where it is.
    pub conflicted: Vec<WorkspaceId>,
    /// Workspaces that failed. The pass carried on without them.
    pub failed: Vec<Failure>,
}

impl Report {
    /// Whether the pass changed nothing and found nothing to report.
    #[must_use]
    pub fn is_quiet(&self) -> bool {
        self.landed.is_empty() && self.conflicted.is_empty() && self.failed.is_empty()
    }
}

/// What became of one workspace in one round.
enum Step {
    /// Nothing to land, or nothing more to do.
    Settled,
    /// It landed, so the trunk moved and the others need another round.
    Landed(CommitId),
    /// It held a conflict, and landed with the verdicts that settled it.
    Reconciled(CommitId, Reconciled),
    /// Its pending change is conflicted and could not be settled.
    Conflicted,
}

/// Rebase one workspace onto the trunk and land its pending change, with a
/// verdict for each conflict it holds.
fn step(
    repo: &dyn Repo,
    id: &WorkspaceId,
    now: SystemTime,
    flush: &dyn Fn(&WorkspaceId),
) -> Result<Step, RepoError> {
    let trunk = repo.trunk()?;
    // What the workspace's client has saved goes into the working copy
    // first. A save made before the trunk moved must be rebased with the
    // rest, or it would be written over the trunk's newer file afterwards
    // and replace it without a conflict.
    flush(id);
    // A rebase of a workspace already on the trunk changes nothing and logs
    // nothing, so there is no need to check first.
    let mut workspace = repo.rebase(id)?;
    if !workspace.conflicts.is_empty() {
        // Sealed now and not at the end of the client's quiet period: until
        // then the conflicted path could not be read.
        workspace = repo.finish(id, &sealed_early(&workspace))?;
    }
    if workspace.pending.is_none() {
        return Ok(Step::Settled);
    }
    Ok(match repo.land(id, &trunk)? {
        LandOutcome::Landed { trunk } => Step::Landed(trunk),
        LandOutcome::Conflicted => settle(repo, &workspace, &trunk, now)?,
        // Someone else moved the trunk between the read and the land. The
        // caller's next round picks this workspace up again.
        LandOutcome::NothingToLand
        | LandOutcome::TrunkMoved { .. }
        | LandOutcome::NotFastForward => Step::Settled,
    })
}

/// The description of a change the pass sealed because it conflicts.
fn sealed_early(workspace: &Workspace) -> String {
    let paths: Vec<&str> = workspace
        .conflicts
        .iter()
        .map(|c| c.path.as_str())
        .collect();
    format!(
        "{} file(s) changed here and on the trunk\n\n{}",
        paths.len(),
        paths.join("\n")
    )
}

/// Land a change that holds conflicts, with the built-in verdict for each.
fn settle(
    repo: &dyn Repo,
    workspace: &Workspace,
    trunk: &CommitId,
    now: SystemTime,
) -> Result<Step, RepoError> {
    let verdicts = reconcile::builtin(repo, workspace, now)?;
    let description = reconcile::describe(&workspace.id, &verdicts);
    let landed = repo.reconcile(&workspace.id, trunk, verdicts.clone(), &description)?;
    Ok(match landed {
        LandOutcome::Landed { trunk } => {
            let workspace = workspace.id.clone();
            Step::Reconciled(
                trunk,
                Reconciled {
                    workspace,
                    verdicts,
                },
            )
        }
        LandOutcome::Conflicted => Step::Conflicted,
        // As in `step`: the next round picks this workspace up again.
        LandOutcome::NothingToLand
        | LandOutcome::TrunkMoved { .. }
        | LandOutcome::NotFastForward => Step::Settled,
    })
}

/// Bring every workspace onto the trunk and land every finished change, one
/// at a time. A change that holds a conflict lands too: first as its author
/// saved it, then the volume's verdict on each conflicted path, in one move
/// of the trunk. See [`Repo::reconcile`] and the crate documentation for the
/// verdicts.
///
/// Workspaces named in `first` are served first, in that order, so that the
/// change finished earliest wins when two of them touch the same file. The
/// rest follow in id order. After a landing the others are rebased onto it and
/// tried again, so one pass leaves nothing behind that could have landed.
///
/// `now` goes into the name of a file that keeps the losing side of a
/// conflict. `flush` is called with a workspace just before it is rebased,
/// and must put everything its client has saved into the working copy. A
/// working copy that then conflicts with the trunk is sealed and reconciled
/// in this pass, without waiting for its client to finish.
///
/// A pass over a volume where nothing can move changes nothing and logs
/// nothing.
///
/// # Errors
///
/// [`RepoError`] only if the volume cannot list its workspaces. A failure
/// inside one workspace goes into [`Report::failed`] and the pass continues.
pub fn pass(
    repo: &dyn Repo,
    first: &[WorkspaceId],
    now: SystemTime,
    flush: &dyn Fn(&WorkspaceId),
) -> Result<Report, RepoError> {
    let mut report = Report::default();
    let mut settled: Vec<WorkspaceId> = Vec::new();
    // Each round lands at least one change or ends the pass, and a workspace
    // has at most one change to land, so this bound is never reached. It is a
    // guard against a hang, not a limit on the work.
    let rounds = repo.workspaces()?.len() + 1;
    for _ in 0..rounds {
        let mut workspaces = repo.workspaces()?;
        workspaces.retain(|w| !settled.contains(&w.id));
        workspaces.sort_by_key(|w| {
            first
                .iter()
                .position(|id| *id == w.id)
                .unwrap_or(usize::MAX)
        });
        let mut moved = false;
        for workspace in &workspaces {
            match step(repo, &workspace.id, now, flush) {
                Ok(Step::Settled) => {}
                Ok(Step::Landed(trunk)) => {
                    moved = true;
                    let workspace = workspace.id.clone();
                    report.landed.push(Landing { workspace, trunk });
                }
                Ok(Step::Reconciled(trunk, reconciled)) => {
                    moved = true;
                    let workspace = workspace.id.clone();
                    report.landed.push(Landing { workspace, trunk });
                    report.reconciled.push(reconciled);
                }
                Ok(Step::Conflicted) => {
                    if !report.conflicted.contains(&workspace.id) {
                        report.conflicted.push(workspace.id.clone());
                    }
                }
                Err(error) => {
                    // Leave it out of later rounds: one broken workspace must
                    // not be retried in a loop while the others wait.
                    settled.push(workspace.id.clone());
                    let workspace = workspace.id.clone();
                    report.failed.push(Failure { workspace, error });
                }
            }
        }
        if !moved {
            break;
        }
    }
    Ok(report)
}
