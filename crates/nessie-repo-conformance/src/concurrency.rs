//! Suite for many callers at once.

use crate::Volumes;
use crate::history::assert_linear;
use crate::support::{read, trunk, write, ws};
use nessie_repo::{LandOutcome, Repo, WorkspaceId};

const CLIENTS: usize = 6;
const ROUNDS: usize = 5;
/// A hang guard, not a tuning knob: each failed attempt means another client
/// landed, and there are only `CLIENTS * ROUNDS` landings in the whole run.
const MAX_ATTEMPTS: usize = CLIENTS * ROUNDS + 1;

fn client(repo: &dyn Repo, id: &WorkspaceId) {
    repo.open_workspace(id).expect("open");
    for round in 0..ROUNDS {
        let file = format!("{}/round{round}.txt", id.login());
        write(repo, id, &file, file.as_bytes());
        repo.finish(id, &file).expect("finish");
        let landed = (0..MAX_ATTEMPTS).any(|_| {
            repo.rebase(id).expect("rebase");
            match repo.land(id, &trunk(repo)).expect("land") {
                LandOutcome::Landed { .. } => true,
                LandOutcome::TrunkMoved { .. } | LandOutcome::NotFastForward => false,
                other => panic!("{id}: unexpected land outcome {other:?}"),
            }
        });
        assert!(landed, "{id}: round {round} never landed");
    }
}

/// Calls from many threads behave as if they ran one at a time: every landing
/// is on the trunk exactly once, in one line, under the right login.
pub(crate) fn concurrent_callers_are_serialized(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let ids: Vec<WorkspaceId> = (0..CLIENTS).map(|n| ws(&format!("user{n}"), "w")).collect();
    std::thread::scope(|scope| {
        for id in &ids {
            scope.spawn(move || client(repo, id));
        }
    });

    let log = repo.trunk_log(usize::MAX).expect("log");
    assert_eq!(
        log.len(),
        CLIENTS * ROUNDS + 1,
        "every landing is one trunk commit, and nothing else is"
    );
    assert_linear(&log);
    for id in &ids {
        let landed = log.iter().filter(|c| c.author == id.login()).count();
        assert_eq!(
            landed, ROUNDS,
            "{id} landed each of its rounds exactly once"
        );
    }

    let workspaces = repo.workspaces().expect("workspaces");
    assert_eq!(
        workspaces.len(),
        CLIENTS,
        "one workspace per client, no strays"
    );
    for workspace in &workspaces {
        assert_eq!(
            workspace.pending, None,
            "{}: nothing left pending",
            workspace.id
        );
        assert!(
            workspace.conflicts.is_empty(),
            "{}: no conflict",
            workspace.id
        );
    }

    let reader = ws("reader", "w");
    repo.open_workspace(&reader).expect("open");
    for id in &ids {
        for round in 0..ROUNDS {
            let file = format!("{}/round{round}.txt", id.login());
            assert_eq!(read(repo, &reader, &file), file.as_bytes());
        }
    }
}
