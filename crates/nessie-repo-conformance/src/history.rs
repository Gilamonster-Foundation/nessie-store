//! Suites for workspaces, the trunk and the operation log.

use crate::Volumes;
use crate::support::{land_file, names, op_count, path, read, rebase_and_land, trunk, write, ws};
use nessie_repo::{CommitInfo, LandOutcome, Repo, RepoError};

/// Panics unless `log` is one unbroken line: each commit's only parent is the
/// next entry, and the last entry is the volume's first commit.
pub(crate) fn assert_linear(log: &[CommitInfo]) {
    for pair in log.windows(2) {
        assert_eq!(
            pair[0].parents,
            [pair[1].id.clone()],
            "every trunk commit has exactly one parent, the commit before it"
        );
    }
    let first = log.last().expect("a trunk log is never empty");
    assert!(first.parents.is_empty(), "the first commit has no parent");
}

fn full_log(repo: &dyn Repo) -> Vec<CommitInfo> {
    repo.trunk_log(usize::MAX)
        .expect("trunk_log should succeed")
}

pub(crate) fn a_new_volume_has_one_commit_and_no_workspaces(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let log = full_log(repo);
    assert_eq!(log.len(), 1, "a new volume's trunk is one commit");
    assert_eq!(log[0].id, trunk(repo), "the log starts at the trunk");
    assert_linear(&log);
    assert!(
        repo.trunk_log(0).expect("log").is_empty(),
        "limit 0 returns nothing"
    );
    assert!(repo.workspaces().expect("workspaces").is_empty());
}

pub(crate) fn opening_a_workspace_creates_it_once(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let id = ws("alice", "laptop");
    let before = op_count(repo);

    let opened = repo.open_workspace(&id).expect("open");
    assert_eq!(opened.id, id);
    assert_eq!(
        opened.base,
        trunk(repo),
        "a new workspace sits on the trunk"
    );
    assert_eq!(opened.pending, None);
    assert!(opened.conflicts.is_empty());
    assert!(names(repo, &id, "").is_empty(), "a new volume has no files");
    let after_open = op_count(repo);
    assert!(after_open > before, "creating a workspace is logged");

    assert_eq!(
        repo.open_workspace(&id).expect("resume"),
        opened,
        "opening an existing workspace resumes it unchanged"
    );
    assert_eq!(op_count(repo), after_open, "resuming is not logged");

    let other = repo.open_workspace(&ws("bob", "desk")).expect("open");
    assert_ne!(
        other.working_copy.change, opened.working_copy.change,
        "each workspace has its own working-copy change"
    );
    let listed = repo.workspaces().expect("workspaces");
    assert_eq!(listed, [opened, other], "workspaces are listed in id order");
}

pub(crate) fn finish_seals_a_pending_change(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let id = ws("alice", "laptop");
    let opened = repo.open_workspace(&id).expect("open");
    let ops = op_count(repo);
    assert_eq!(
        repo.finish(&id, "nothing").expect("finish"),
        opened,
        "finishing an empty working copy does nothing"
    );
    assert_eq!(op_count(repo), ops, "and is not logged");

    let saved = write(repo, &id, "a.txt", b"a");
    let log = full_log(repo);
    let finished = repo.finish(&id, "add a").expect("finish");
    let pending = finished
        .pending
        .clone()
        .expect("finish leaves a pending change");
    assert_eq!(
        pending.change, saved.working_copy.change,
        "the pending change is the change the working copy was"
    );
    assert_ne!(
        finished.working_copy.change, pending.change,
        "finish starts a new change for the working copy"
    );
    assert_eq!(finished.base, opened.base);
    assert_eq!(
        read(repo, &id, "a.txt"),
        b"a",
        "finished work stays visible"
    );
    assert_eq!(full_log(repo), log, "finishing does not move the trunk");

    let ops = op_count(repo);
    assert_eq!(repo.finish(&id, "again").expect("finish"), finished);
    assert_eq!(
        op_count(repo),
        ops,
        "finishing with nothing new does nothing"
    );
    assert!(matches!(
        repo.finish(&ws("nobody", "none"), "x"),
        Err(RepoError::UnknownWorkspace(_))
    ));
}

pub(crate) fn landing_is_a_checked_fast_forward(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    let start = trunk(repo);

    assert_eq!(
        repo.land(&alice, &start).expect("land"),
        LandOutcome::NothingToLand
    );

    write(repo, &alice, "a.txt", b"a");
    let finished = repo.finish(&alice, "add a.txt").expect("finish");
    let pending = finished.pending.expect("pending");
    write(repo, &bob, "b.txt", b"b");
    repo.finish(&bob, "add b.txt").expect("finish");
    let ops = op_count(repo);

    // Any id that is not the trunk stands in for a stale read of it.
    let stale = finished.working_copy.commit;
    assert_eq!(
        repo.land(&alice, &stale).expect("land"),
        LandOutcome::TrunkMoved {
            trunk: start.clone()
        },
        "a land against the wrong trunk id is refused and says where the trunk is"
    );
    assert_eq!(trunk(repo), start);
    assert_eq!(op_count(repo), ops, "a refused land is not logged");

    assert_eq!(
        repo.land(&alice, &start).expect("land"),
        LandOutcome::Landed {
            trunk: pending.commit.clone()
        },
        "landing moves the trunk to the pending commit, unchanged"
    );
    assert_eq!(trunk(repo), pending.commit);
    assert!(op_count(repo) > ops, "a landing is logged");
    let after = repo.open_workspace(&alice).expect("state");
    assert_eq!(after.pending, None, "nothing is pending after landing");
    assert_eq!(
        after.base, pending.commit,
        "the workspace sits on the new trunk"
    );
    assert_eq!(read(repo, &alice, "a.txt"), b"a");

    let log = full_log(repo);
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].id, pending.commit);
    assert_eq!(log[0].change, pending.change);
    assert_eq!(
        log[0].author, "alice",
        "a landed commit is authored by its login"
    );
    assert_eq!(log[0].description, "add a.txt");
    assert_linear(&log);

    let ops = op_count(repo);
    assert_eq!(
        repo.land(&bob, &trunk(repo)).expect("land"),
        LandOutcome::NotFastForward,
        "a workspace that is not on the current trunk cannot land"
    );
    assert_eq!(trunk(repo), pending.commit);
    assert_eq!(op_count(repo), ops);
    assert!(matches!(
        repo.land(&ws("nobody", "none"), &start),
        Err(RepoError::UnknownWorkspace(_))
    ));
}

pub(crate) fn rebased_workspaces_land_in_a_line(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let (alice, bob, carol) = (ws("alice", "laptop"), ws("bob", "desk"), ws("carol", "tab"));
    for id in [&alice, &bob, &carol] {
        repo.open_workspace(id).expect("open");
    }
    write(repo, &bob, "b.txt", b"b");
    let bob_before = repo.finish(&bob, "add b.txt").expect("finish");
    let carol_before = write(repo, &carol, "c.txt", b"unfinished");
    land_file(repo, &alice, "a.txt", b"a");

    let rebased = repo.rebase(&bob).expect("a rebase always succeeds");
    assert_eq!(
        rebased.base,
        trunk(repo),
        "a rebased workspace sits on the trunk"
    );
    assert!(
        rebased.conflicts.is_empty(),
        "different files do not conflict"
    );
    let (old, new) = (
        bob_before.pending.expect("pending"),
        rebased.pending.clone().expect("pending survives a rebase"),
    );
    assert_eq!(new.change, old.change, "a rebase keeps the change id");
    assert_ne!(
        new.commit, old.commit,
        "a rebase gives the change a new commit id"
    );
    assert_eq!(names(repo, &bob, ""), ["a.txt", "b.txt"]);

    let ops = op_count(repo);
    assert_eq!(
        repo.rebase(&bob).expect("rebase"),
        rebased,
        "rebasing a workspace that is on the trunk does nothing"
    );
    assert_eq!(op_count(repo), ops, "and is not logged");

    assert_eq!(
        repo.land(&bob, &trunk(repo)).expect("land"),
        LandOutcome::Landed { trunk: new.commit }
    );
    let log = full_log(repo);
    assert_eq!(log.len(), 3, "two landed changes are two commits");
    assert_eq!(
        [log[0].author.as_str(), log[1].author.as_str()],
        ["bob", "alice"],
        "each commit is authored by the login that made it"
    );
    assert_linear(&log);

    // A workspace with only unfinished work is carried along as well.
    let carried = repo.rebase(&carol).expect("rebase");
    assert_eq!(carried.base, trunk(repo));
    assert_eq!(carried.pending, None);
    assert_eq!(
        carried.working_copy.change, carol_before.working_copy.change,
        "the working copy keeps its change id through a rebase"
    );
    assert_eq!(names(repo, &carol, ""), ["a.txt", "b.txt", "c.txt"]);
    assert_eq!(read(repo, &carol, "c.txt"), b"unfinished");

    repo.rebase(&alice).expect("rebase");
    assert_eq!(
        read(repo, &alice, "b.txt"),
        b"b",
        "landed work reaches everyone"
    );
    assert!(matches!(
        repo.rebase(&ws("nobody", "none")),
        Err(RepoError::UnknownWorkspace(_))
    ));
}

/// A workspace holds at most one pending change: finishing again before it
/// lands folds the new work into it, and it lands as one commit.
pub(crate) fn finishing_twice_before_landing_folds(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let id = ws("alice", "laptop");
    repo.open_workspace(&id).expect("open");
    write(repo, &id, "one.txt", b"1");
    let first = repo
        .finish(&id, "first")
        .expect("finish")
        .pending
        .expect("pending");
    write(repo, &id, "two.txt", b"2");
    let folded = repo.finish(&id, "second").expect("finish");
    let second = folded.pending.clone().expect("pending");
    assert_eq!(
        second.change, first.change,
        "the second finish folds into the first"
    );
    assert_ne!(second.commit, first.commit);

    assert!(matches!(
        rebase_and_land(repo, &id),
        LandOutcome::Landed { .. }
    ));
    let log = full_log(repo);
    assert_eq!(log.len(), 2, "the folded change lands as one commit");
    assert_eq!(log[0].description, "second", "with the newest description");
    let reader = ws("bob", "desk");
    repo.open_workspace(&reader).expect("open");
    assert_eq!(names(repo, &reader, ""), ["one.txt", "two.txt"]);
}

pub(crate) fn state_survives_a_reopen(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    write(repo.as_ref(), &bob, "pending.txt", b"finished, not landed");
    repo.finish(&bob, "pending work").expect("finish");
    write(repo.as_ref(), &bob, "draft.txt", b"saved, not finished");
    land_file(repo.as_ref(), &alice, "a.txt", b"a");
    let (head, log, workspaces) = (
        trunk(repo.as_ref()),
        full_log(repo.as_ref()),
        repo.workspaces().expect("workspaces"),
    );

    let repo = volumes.reopen(repo);
    let repo = repo.as_ref();
    assert_eq!(trunk(repo), head, "the trunk survives a reopen");
    assert_eq!(full_log(repo), log, "so does its history");
    assert_eq!(
        repo.workspaces().expect("workspaces"),
        workspaces,
        "and every workspace, with the same ids"
    );
    assert_eq!(read(repo, &bob, "draft.txt"), b"saved, not finished");
    assert_eq!(read(repo, &bob, "pending.txt"), b"finished, not landed");

    assert!(
        matches!(rebase_and_land(repo, &bob), LandOutcome::Landed { .. }),
        "a resumed workspace carries on where it stopped"
    );
    assert_eq!(names(repo, &bob, ""), ["a.txt", "draft.txt", "pending.txt"]);
}

pub(crate) fn only_changes_are_logged(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    let mut count = op_count(repo);
    let mut grew = |what: &str| {
        let now = op_count(repo);
        assert!(now > count, "{what} is logged");
        count = now;
    };
    repo.open_workspace(&alice).expect("open");
    grew("opening a workspace");
    repo.open_workspace(&bob).expect("open");
    write(repo, &alice, "a.txt", b"a");
    grew("a save");
    repo.finish(&alice, "add a").expect("finish");
    grew("a finish");
    repo.land(&alice, &trunk(repo)).expect("land");
    grew("a landing");
    repo.rebase(&bob).expect("rebase");
    grew("a rebase that moves the workspace");

    let all = repo.operations(usize::MAX).expect("operations");
    repo.trunk_log(usize::MAX).expect("log");
    repo.workspaces().expect("workspaces");
    repo.entry(&alice, &path("a.txt")).expect("entry");
    repo.list(&alice, &path("")).expect("list");
    read(repo, &alice, "a.txt");
    assert_eq!(
        repo.operations(usize::MAX).expect("operations"),
        all,
        "reading is not logged"
    );

    let mut ids: Vec<_> = all.iter().map(|op| op.id.clone()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), all.len(), "operation ids are unique");
    assert!(
        all.iter().all(|op| !op.description.is_empty()),
        "every operation says what it did"
    );
    assert_eq!(
        repo.operations(2).expect("operations"),
        all[..2],
        "the log is newest first and honours the limit"
    );
}

pub(crate) fn pruning_keeps_everything_but_old_operations(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    for n in 0..3 {
        land_file(repo, &alice, &format!("a{n}.txt"), b"a");
    }
    write(repo, &bob, "pending.txt", b"p");
    repo.finish(&bob, "pending work").expect("finish");
    write(repo, &bob, "draft.txt", b"d");

    let before = repo.operations(usize::MAX).expect("operations");
    assert!(
        before.len() > 4,
        "the scenario makes enough operations to prune"
    );
    let (head, log, workspaces) = (
        trunk(repo),
        full_log(repo),
        repo.workspaces().expect("workspaces"),
    );

    assert_eq!(
        repo.prune(before.len()).expect("prune").operations,
        0,
        "with no more than `keep` operations nothing is forgotten"
    );
    assert_eq!(
        repo.operations(usize::MAX).expect("operations"),
        before,
        "and nothing is recorded"
    );

    let pruned = repo.prune(3).expect("prune");
    assert_eq!(
        pruned.operations,
        before.len() - 3,
        "all but the newest 3 go"
    );
    let after = repo.operations(usize::MAX).expect("operations");
    assert_eq!(
        after.len(),
        4,
        "the 3 kept operations and the record of the prune"
    );
    let described = |ops: &[nessie_repo::Operation]| -> Vec<String> {
        ops.iter().map(|op| op.description.clone()).collect()
    };
    assert_eq!(
        described(&after[1..]),
        described(&before[..3]),
        "the newest operations are the ones kept"
    );

    assert_eq!(trunk(repo), head, "pruning keeps the trunk");
    assert_eq!(full_log(repo), log, "and its history");
    assert_eq!(
        repo.workspaces().expect("workspaces"),
        workspaces,
        "and every workspace"
    );
    assert_eq!(read(repo, &bob, "draft.txt"), b"d");
    assert_eq!(read(repo, &bob, "pending.txt"), b"p");
    assert_eq!(read(repo, &alice, "a0.txt"), b"a");
    assert!(
        matches!(rebase_and_land(repo, &bob), LandOutcome::Landed { .. }),
        "work carries on after a prune"
    );

    // A volume nobody has opened still keeps its trunk, even with `keep` at 0.
    let untouched = volumes.create();
    let head = trunk(untouched.as_ref());
    untouched.prune(0).expect("prune");
    assert_eq!(full_log(untouched.as_ref())[0].id, head);
    assert_eq!(
        op_count(untouched.as_ref()),
        1,
        "keeping 0 operations leaves only the record of the prune"
    );
}
