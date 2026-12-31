//! Suites for recorded conflicts: they block nobody, and a clean save clears them.

use crate::Volumes;
use crate::history::assert_linear;
use crate::support::{kind, land_file, names, path, read, rebase_and_land, trunk, write, ws};
use nessie_repo::{Conflict, Edit, EntryKind, LandOutcome, Repo, RepoError, WorkspaceId};

/// Make `loser` conflict with the trunk at `p`: both replace the whole file,
/// `winner` lands first, then `loser` is rebased onto it.
fn collide(repo: &dyn Repo, winner: &WorkspaceId, loser: &WorkspaceId, p: &str) {
    write(repo, loser, p, b"the loser's version");
    repo.finish(loser, "lose").expect("finish");
    land_file(repo, winner, p, b"the winner's version");
    let rebased = repo
        .rebase(loser)
        .expect("a rebase succeeds even when it conflicts");
    assert_eq!(
        rebased.conflicts,
        [Conflict { path: path(p) }],
        "the rebased workspace lists the conflicted path"
    );
}

pub(crate) fn a_conflict_is_recorded_and_blocks_nobody(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let (alice, bob, carol) = (ws("alice", "laptop"), ws("bob", "desk"), ws("carol", "tab"));
    for id in [&alice, &bob, &carol] {
        repo.open_workspace(id).expect("open");
    }
    write(repo.as_ref(), &bob, "bob.txt", b"only bob touched this");
    collide(repo.as_ref(), &alice, &bob, "shared.txt");
    let head = trunk(repo.as_ref());

    // The conflict is recorded, visibly, and survives a restart.
    let repo = volumes.reopen(repo);
    let repo = repo.as_ref();
    let state = repo.open_workspace(&bob).expect("state");
    assert_eq!(
        state.conflicts,
        [Conflict {
            path: path("shared.txt")
        }]
    );
    assert_eq!(kind(repo, &bob, "shared.txt"), EntryKind::Conflict);
    assert!(matches!(
        repo.read(&bob, &path("shared.txt")),
        Err(RepoError::Conflicted(_))
    ));
    assert_eq!(names(repo, &bob, ""), ["bob.txt", "shared.txt"]);
    assert_eq!(read(repo, &bob, "bob.txt"), b"only bob touched this");

    // The trunk refuses it and stays clean.
    assert_eq!(
        repo.land(&bob, &head).expect("land"),
        LandOutcome::Conflicted,
        "a conflicted change cannot land"
    );
    assert_eq!(trunk(repo), head);
    assert_eq!(read(repo, &alice, "shared.txt"), b"the winner's version");

    // Everyone else carries on, and so does the conflicted workspace.
    land_file(repo, &carol, "carol.txt", b"c");
    land_file(repo, &alice, "more.txt", b"m");
    let again = repo.rebase(&bob).expect("rebase");
    assert_eq!(
        again.conflicts,
        [Conflict {
            path: path("shared.txt")
        }],
        "the conflict stays, and stays at one path, as the trunk moves on"
    );
    assert_eq!(
        names(repo, &bob, ""),
        ["bob.txt", "carol.txt", "more.txt", "shared.txt"]
    );
    let saved = write(repo, &bob, "unrelated.txt", b"still working");
    assert_eq!(
        saved.conflicts,
        [Conflict {
            path: path("shared.txt")
        }]
    );
    assert_linear(&repo.trunk_log(usize::MAX).expect("log"));
}

pub(crate) fn saving_a_clean_file_resolves_and_lands(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    write(repo, &bob, "bob.txt", b"b");
    collide(repo, &alice, &bob, "shared.txt");
    let conflicted = repo
        .open_workspace(&bob)
        .expect("state")
        .pending
        .expect("the conflicted change is pending");

    let saved = write(repo, &bob, "shared.txt", b"both, merged by hand");
    assert!(
        saved.conflicts.is_empty(),
        "a clean save clears the conflict in the working copy"
    );
    assert_eq!(read(repo, &bob, "shared.txt"), b"both, merged by hand");
    assert_eq!(
        repo.land(&bob, &trunk(repo)).expect("land"),
        LandOutcome::Conflicted,
        "the pending change is still conflicted until the fix is finished"
    );

    let resolved = repo.finish(&bob, "merge shared.txt").expect("finish");
    let pending = resolved.pending.clone().expect("pending");
    assert_eq!(
        pending.change, conflicted.change,
        "the fix is folded into the conflicted change"
    );
    assert!(resolved.conflicts.is_empty());
    assert_eq!(
        rebase_and_land(repo, &bob),
        LandOutcome::Landed {
            trunk: pending.commit
        }
    );

    let log = repo.trunk_log(usize::MAX).expect("log");
    assert_eq!(log.len(), 3, "the resolved change lands as one commit");
    assert_eq!(
        (log[0].author.as_str(), log[0].description.as_str()),
        ("bob", "merge shared.txt")
    );
    assert_linear(&log);
    repo.rebase(&alice).expect("rebase");
    assert_eq!(read(repo, &alice, "shared.txt"), b"both, merged by hand");
    assert_eq!(read(repo, &alice, "bob.txt"), b"b");

    // Removing the conflicted path resolves it too.
    collide(repo, &bob, &alice, "second.txt");
    let removed = repo
        .apply(
            &alice,
            vec![Edit::Remove {
                path: path("second.txt"),
            }],
        )
        .expect("a conflicted path can be removed");
    assert!(removed.conflicts.is_empty(), "removal clears the conflict");
    repo.finish(&alice, "drop second.txt").expect("finish");
    assert!(matches!(
        rebase_and_land(repo, &alice),
        LandOutcome::Landed { .. }
    ));
    repo.rebase(&bob).expect("rebase");
    assert!(matches!(
        repo.entry(&bob, &path("second.txt")),
        Err(RepoError::NotFound(_))
    ));
}
