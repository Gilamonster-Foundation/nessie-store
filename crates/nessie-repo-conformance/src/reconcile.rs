//! Suites for reconciling: a conflicted change lands as its author saved it,
//! the volume's verdicts land on top, and the trunk moves once.

use crate::Volumes;
use crate::history::assert_linear;
use crate::support::{
    kind, land_file, names, op_count, path, read, rebase_and_land, trunk, write, write_edit, ws,
};
use nessie_repo::{Edit, EntryKind, LandOutcome, Repo, RepoError, Verdict, WorkspaceId};

/// Make `loser` conflict with the trunk at `p`, both having started from one
/// file: `winner` lands its version first, then `loser` is rebased onto it.
fn collide(repo: &dyn Repo, winner: &WorkspaceId, loser: &WorkspaceId, p: &str) {
    land_file(repo, winner, p, b"where both began");
    repo.rebase(loser).expect("rebase");
    write(repo, loser, p, b"the loser's version");
    repo.finish(loser, "the loser's change").expect("finish");
    land_file(repo, winner, p, b"the winner's version");
    let rebased = repo.rebase(loser).expect("rebase");
    assert_eq!(rebased.conflicts.len(), 1, "{p} is conflicted");
}

fn keep_both(sibling: &str) -> Verdict {
    Verdict::KeepBoth {
        sibling: path(sibling),
    }
}

/// The trunk's newest commits as (author, description), newest first.
fn newest(repo: &dyn Repo, count: usize) -> Vec<(String, String)> {
    let log = repo.trunk_log(usize::MAX).expect("log");
    assert_linear(&log);
    log.into_iter()
        .take(count)
        .map(|c| (c.author, c.description))
        .collect()
}

fn pair(author: &str, description: &str) -> (String, String) {
    (author.to_owned(), description.to_owned())
}

pub(crate) fn keeping_both_lands_the_change_and_then_the_verdict(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    write(repo.as_ref(), &bob, "bob.txt", b"only bob touched this");
    collide(repo.as_ref(), &alice, &bob, "shared.txt");
    // Saved but not finished: it stays in the working copy.
    write(repo.as_ref(), &bob, "draft.txt", b"not finished");
    let before = trunk(repo.as_ref());
    let pending = repo.open_workspace(&bob).expect("state").pending;
    let pending = pending.expect("the conflicted change is pending");

    // A verdict for a path that holds no conflict is ignored.
    let verdicts = vec![
        (path("bob.txt"), Verdict::TakeTrunk),
        (path("shared.txt"), keep_both("shared.conflict-bob.txt")),
    ];
    let landed = repo
        .reconcile(&bob, &before, verdicts, "reconcile shared.txt")
        .expect("reconcile");
    let LandOutcome::Landed { trunk: head } = landed else {
        panic!("a conflicted change with a verdict should land, got {landed:?}");
    };
    assert_eq!(trunk(repo.as_ref()), head);

    // Two commits in one move: the change as bob saved it, then the verdict
    // as the volume's own commit.
    let log = repo.trunk_log(2).expect("log");
    assert_eq!(log[0].id, head);
    assert_eq!(
        log[1].change, pending.change,
        "the change lands under its own change id"
    );
    assert_eq!(
        newest(repo.as_ref(), 3),
        [
            pair("", "reconcile shared.txt"),
            pair("bob", "the loser's change"),
            pair("alice", "add shared.txt"),
        ]
    );

    // It survives a restart, and both versions are files for everyone.
    let repo = volumes.reopen(repo);
    let repo = repo.as_ref();
    let state = repo.open_workspace(&bob).expect("state");
    assert!(state.conflicts.is_empty() && state.pending.is_none());
    assert_eq!(state.base, head, "the workspace sits on the new trunk");
    repo.rebase(&alice).expect("rebase");
    for id in [&alice, &bob] {
        assert_eq!(read(repo, id, "shared.txt"), b"the winner's version");
        assert_eq!(
            read(repo, id, "shared.conflict-bob.txt"),
            b"the loser's version"
        );
        assert_eq!(read(repo, id, "bob.txt"), b"only bob touched this");
    }
    assert_eq!(read(repo, &bob, "draft.txt"), b"not finished");
    assert!(
        matches!(
            repo.entry(&alice, &path("draft.txt")),
            Err(RepoError::NotFound(_))
        ),
        "what the working copy had not finished did not land"
    );
    repo.finish(&bob, "the draft").expect("finish");
    assert!(matches!(
        rebase_and_land(repo, &bob),
        LandOutcome::Landed { .. }
    ));
}

pub(crate) fn a_verdict_can_take_either_side(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");

    collide(repo, &alice, &bob, "trunk-wins.txt");
    let verdicts = vec![(path("trunk-wins.txt"), Verdict::TakeTrunk)];
    let landed = repo.reconcile(&bob, &trunk(repo), verdicts, "take the trunk's");
    assert!(
        matches!(landed, Ok(LandOutcome::Landed { .. })),
        "{landed:?}"
    );
    assert_eq!(read(repo, &bob, "trunk-wins.txt"), b"the winner's version");
    assert_eq!(
        newest(repo, 2),
        [
            pair("", "take the trunk's"),
            pair("bob", "the loser's change")
        ],
        "the losing side still landed, as its own commit"
    );

    // Taking the incoming side changes nothing after the change itself, so
    // there is no second commit.
    collide(repo, &alice, &bob, "incoming-wins.txt");
    let verdicts = vec![(path("incoming-wins.txt"), Verdict::TakeIncoming)];
    let landed = repo.reconcile(&bob, &trunk(repo), verdicts, "not used");
    assert!(
        matches!(landed, Ok(LandOutcome::Landed { .. })),
        "{landed:?}"
    );
    assert_eq!(
        newest(repo, 2),
        [
            pair("bob", "the loser's change"),
            pair("alice", "add incoming-wins.txt")
        ]
    );
    repo.rebase(&alice).expect("rebase");
    assert_eq!(
        read(repo, &alice, "incoming-wins.txt"),
        b"the loser's version"
    );

    // A change with no conflict lands as `land` lands it.
    write(repo, &bob, "plain.txt", b"no conflict here");
    repo.finish(&bob, "a plain change").expect("finish");
    let landed = repo.reconcile(&bob, &trunk(repo), Vec::new(), "not used");
    assert!(
        matches!(landed, Ok(LandOutcome::Landed { .. })),
        "{landed:?}"
    );
    assert_eq!(newest(repo, 1), [pair("bob", "a plain change")]);
}

pub(crate) fn a_verdict_moves_what_each_side_held(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    for p in ["gone-here.txt", "gone-there.txt", "link.txt"] {
        land_file(repo, &alice, p, b"where both began");
    }
    repo.rebase(&bob).expect("rebase");

    // Bob: a removal, a change, a file turned into a link, and a directory.
    let edits = vec![
        Edit::Remove {
            path: path("gone-here.txt"),
        },
        write_edit("gone-there.txt", b"bob changed this"),
        Edit::Symlink {
            path: path("link.txt"),
            target: "elsewhere".to_owned(),
        },
        write_edit("a/inner.txt", b"bob made a directory"),
    ];
    repo.apply(&bob, edits).expect("apply");
    repo.finish(&bob, "bob's side").expect("finish");

    // Alice, landing first: a change, a removal, an executable file, and a
    // file where bob has a directory.
    let edits = vec![
        write_edit("gone-here.txt", b"alice changed this"),
        Edit::Remove {
            path: path("gone-there.txt"),
        },
        Edit::Write {
            path: path("link.txt"),
            contents: Box::new(std::io::Cursor::new(b"run me".to_vec())),
            executable: true,
        },
        write_edit("a", b"alice made a file"),
    ];
    repo.apply(&alice, edits).expect("apply");
    repo.finish(&alice, "alice's side").expect("finish");
    assert!(matches!(
        rebase_and_land(repo, &alice),
        LandOutcome::Landed { .. }
    ));
    let rebased = repo.rebase(&bob).expect("rebase");
    assert_eq!(rebased.conflicts.len(), 4);

    let verdicts = vec![
        (path("a"), keep_both("a.conflict-bob")),
        (path("gone-here.txt"), Verdict::TakeTrunk),
        (path("gone-there.txt"), keep_both("unused.txt")),
        (path("link.txt"), keep_both("link.conflict-bob.txt")),
    ];
    let landed = repo.reconcile(&bob, &trunk(repo), verdicts, "reconcile four paths");
    assert!(
        matches!(landed, Ok(LandOutcome::Landed { .. })),
        "{landed:?}"
    );
    repo.rebase(&alice).expect("rebase");
    for id in [&alice, &bob] {
        // A file against a directory: both, under two names.
        assert_eq!(read(repo, id, "a"), b"alice made a file");
        assert_eq!(kind(repo, id, "a.conflict-bob"), EntryKind::Dir);
        assert_eq!(
            read(repo, id, "a.conflict-bob/inner.txt"),
            b"bob made a directory"
        );
        // Bob's removal lost to alice's change.
        assert_eq!(read(repo, id, "gone-here.txt"), b"alice changed this");
        // Alice removed it and bob changed it: keeping both puts bob's file
        // under the sibling name and leaves the path removed.
        assert_eq!(read(repo, id, "unused.txt"), b"bob changed this");
        assert!(matches!(
            repo.entry(id, &path("gone-there.txt")),
            Err(RepoError::NotFound(_))
        ));
        // A link and an executable file keep what they are.
        assert_eq!(
            kind(repo, id, "link.txt"),
            EntryKind::File {
                size: 6,
                executable: true
            }
        );
        assert_eq!(
            kind(repo, id, "link.conflict-bob.txt"),
            EntryKind::Symlink {
                target: "elsewhere".to_owned()
            }
        );
        assert_eq!(
            names(repo, id, ""),
            [
                "a",
                "a.conflict-bob",
                "gone-here.txt",
                "link.conflict-bob.txt",
                "link.txt",
                "unused.txt"
            ]
        );
    }
}

pub(crate) fn a_reconcile_that_cannot_settle_changes_nothing(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    assert_eq!(
        repo.reconcile(&bob, &trunk(repo), Vec::new(), "nothing")
            .expect("reconcile"),
        LandOutcome::NothingToLand
    );
    assert!(matches!(
        repo.reconcile(&ws("nobody", "here"), &trunk(repo), Vec::new(), "nothing"),
        Err(RepoError::UnknownWorkspace(_))
    ));
    land_file(repo, &alice, "taken.txt", b"already here");
    collide(repo, &alice, &bob, "shared.txt");
    let (head, ops) = (trunk(repo), op_count(repo));
    let one = |verdict: Verdict| vec![(path("shared.txt"), verdict)];

    assert_eq!(
        repo.reconcile(&bob, &head, Vec::new(), "no verdict")
            .expect("reconcile"),
        LandOutcome::Conflicted,
        "a conflict with no verdict is not settled"
    );
    let stale = repo.trunk_log(2).expect("log")[1].id.clone();
    assert_eq!(
        repo.reconcile(&bob, &stale, one(Verdict::TakeTrunk), "stale")
            .expect("reconcile"),
        LandOutcome::TrunkMoved {
            trunk: head.clone()
        }
    );
    for (sibling, why) in [
        ("taken.txt", "a sibling that is taken"),
        ("shared.txt", "a sibling that is the path itself"),
        ("", "the root as a sibling"),
    ] {
        assert!(
            matches!(
                repo.reconcile(&bob, &head, one(keep_both(sibling)), "bad sibling"),
                Err(RepoError::InvalidPath(_))
            ),
            "{why} is refused"
        );
    }
    assert!(
        matches!(
            repo.reconcile(
                &bob,
                &head,
                one(keep_both("taken.txt/under")),
                "bad sibling"
            ),
            Err(RepoError::NotADirectory(_))
        ),
        "a sibling under a file is refused"
    );
    assert_eq!(
        (trunk(repo), op_count(repo)),
        (head.clone(), ops),
        "nothing moved and nothing was logged"
    );
    let state = repo.open_workspace(&bob).expect("state");
    assert_eq!(state.conflicts.len(), 1, "the conflict is still recorded");

    // The working copy saves over the conflict: reconciling now would throw
    // that save away, so it waits until the save is finished.
    write(repo, &bob, "shared.txt", b"bob looked and fixed it");
    assert_eq!(
        repo.reconcile(&bob, &head, one(Verdict::TakeTrunk), "too late")
            .expect("reconcile"),
        LandOutcome::Conflicted
    );
    assert_eq!(trunk(repo), head);
    assert_eq!(read(repo, &bob, "shared.txt"), b"bob looked and fixed it");
}
