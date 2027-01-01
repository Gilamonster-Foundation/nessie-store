//! Suites for submitting: a change made away from the volume meets the trunk
//! from what its author saw, not from what the trunk holds by now.

use crate::Volumes;
use crate::support::{
    land_file, op_count, path, read, rebase_and_land, trunk, write, write_edit, ws,
};
use nessie_repo::{Edit, EntryKind, LandOutcome, Repo, RepoError, WorkspaceId};

fn remove(p: &str) -> Edit {
    Edit::Remove { path: path(p) }
}

fn lands(repo: &dyn Repo, id: &WorkspaceId) {
    let landed = rebase_and_land(repo, id);
    assert!(matches!(landed, LandOutcome::Landed { .. }), "{landed:?}");
}

pub(crate) fn a_submitted_change_lands_on_a_trunk_that_moved(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    land_file(repo.as_ref(), &alice, "old.txt", b"old");
    let base = trunk(repo.as_ref());
    land_file(repo.as_ref(), &alice, "meanwhile.txt", b"meanwhile");

    let edits = vec![remove("old.txt"), write_edit("dir/new.txt", b"new")];
    let state = repo
        .submit(&bob, &base, Vec::new(), edits, "made offline")
        .expect("submit");
    assert_eq!(state.base, trunk(repo.as_ref()), "it sits on the trunk now");
    assert!(state.pending.is_some() && state.conflicts.is_empty());

    let repo = volumes.reopen(repo);
    let repo = repo.as_ref();
    lands(repo, &bob);
    let log = repo.trunk_log(1).expect("log");
    assert_eq!(
        (log[0].author.as_str(), log[0].description.as_str()),
        ("bob", "made offline")
    );
    repo.rebase(&alice).expect("rebase");
    for id in [&alice, &bob] {
        assert_eq!(read(repo, id, "dir/new.txt"), b"new");
        assert_eq!(read(repo, id, "meanwhile.txt"), b"meanwhile");
        assert!(matches!(
            repo.entry(id, &path("old.txt")),
            Err(RepoError::NotFound(_))
        ));
    }

    // The same change again is still a change, so that its description lands.
    let edits = vec![write_edit("dir/new.txt", b"new")];
    let again = repo
        .submit(&bob, &trunk(repo), Vec::new(), edits, "nothing new")
        .expect("submit");
    assert!(again.pending.is_some(), "a change that changes nothing");
    lands(repo, &bob);
    let log = repo.trunk_log(1).expect("log");
    assert_eq!(log[0].description, "nothing new");
}

pub(crate) fn a_path_changed_on_both_sides_conflicts(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    land_file(repo, &alice, "shared.txt", b"what bob saw");
    let base = trunk(repo);
    land_file(repo, &alice, "shared.txt", b"alice, meanwhile");

    let edits = vec![write_edit("shared.txt", b"bob, offline")];
    let state = repo
        .submit(&bob, &base, Vec::new(), edits, "made offline")
        .expect("submit");
    assert_eq!(state.conflicts.len(), 1);
    let conflict = &state.conflicts[0];
    assert_eq!(conflict.path, path("shared.txt"));
    let sides = conflict.sides.as_ref().expect("three sides");
    let size = |kind: &Option<EntryKind>| match kind {
        Some(EntryKind::File { size, .. }) => *size,
        other => panic!("expected a file, got {other:?}"),
    };
    assert_eq!(
        (size(&sides.base), size(&sides.trunk), size(&sides.incoming)),
        (12, 16, 12),
        "each side is what it was"
    );
    assert_eq!(
        rebase_and_land(repo, &bob),
        LandOutcome::Conflicted,
        "nothing newer is overwritten"
    );
}

/// The second of two changes made offline must not conflict with the first
/// once that has landed, and must still conflict with somebody else's.
pub(crate) fn a_later_change_builds_on_an_earlier_one(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    land_file(repo, &alice, "mine.txt", b"start");
    land_file(repo, &alice, "shared.txt", b"start");
    let base = trunk(repo);

    let first = || vec![write_edit("mine.txt", b"first")];
    repo.submit(&bob, &base, Vec::new(), first(), "one")
        .expect("submit");
    lands(repo, &bob);
    repo.rebase(&alice).expect("rebase");
    land_file(repo, &alice, "shared.txt", b"alice, meanwhile");

    let second = vec![write_edit("mine.txt", b"second")];
    let state = repo
        .submit(&bob, &base, first(), second, "two")
        .expect("submit");
    assert!(state.conflicts.is_empty(), "{:?}", state.conflicts);
    lands(repo, &bob);
    assert_eq!(read(repo, &bob, "mine.txt"), b"second");
    assert_eq!(read(repo, &bob, "shared.txt"), b"alice, meanwhile");

    let third = vec![write_edit("shared.txt", b"bob, offline")];
    let before = vec![write_edit("mine.txt", b"second")];
    let state = repo
        .submit(&bob, &base, before, third, "three")
        .expect("submit");
    let paths: Vec<_> = state.conflicts.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["shared.txt"]);
}

pub(crate) fn a_busy_workspace_and_a_bad_change_are_refused(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let bob = ws("bob", "desk");
    let base = trunk(repo);
    let edits = || vec![write_edit("a.txt", b"a")];
    assert!(matches!(
        repo.submit(&bob, &base, Vec::new(), edits(), "x"),
        Err(RepoError::UnknownWorkspace(_))
    ));
    repo.open_workspace(&bob).expect("open");

    write(repo, &bob, "draft.txt", b"saved, not finished");
    let before = op_count(repo);
    assert!(matches!(
        repo.submit(&bob, &base, Vec::new(), edits(), "x"),
        Err(RepoError::Busy(_))
    ));
    assert_eq!(read(repo, &bob, "draft.txt"), b"saved, not finished");
    assert_eq!(op_count(repo), before);
    repo.finish(&bob, "the draft").expect("finish");
    assert!(matches!(
        repo.submit(&bob, &base, Vec::new(), edits(), "x"),
        Err(RepoError::Busy(_))
    ));
    lands(repo, &bob);

    let before = op_count(repo);
    let nowhere = nessie_repo::CommitId::from_bytes([0xee; 20]);
    assert!(matches!(
        repo.submit(&bob, &nowhere, Vec::new(), edits(), "x"),
        Err(RepoError::UnknownCommit(_))
    ));
    assert!(matches!(
        repo.submit(&bob, &base, Vec::new(), vec![remove("not-there")], "x"),
        Err(RepoError::NotFound(_))
    ));
    assert_eq!(op_count(repo), before, "a refusal changes nothing");
}
