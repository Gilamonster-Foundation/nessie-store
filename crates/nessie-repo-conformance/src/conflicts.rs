//! Suites for recorded conflicts: they block nobody, they keep what each side
//! held, and a clean save clears them.

use crate::Volumes;
use crate::history::assert_linear;
use crate::support::{
    kind, land_file, names, path, read, rebase_and_land, trunk, write, write_edit, ws,
};
use nessie_repo::{
    Conflict, Edit, EntryKind, LandOutcome, Repo, RepoError, RepoPath, Side, Sides, Workspace,
    WorkspaceId,
};
use std::io::{Cursor, Read};

/// The conflicted paths in a workspace's state.
fn conflicted(state: &Workspace) -> Vec<RepoPath> {
    state.conflicts.iter().map(|c| c.path.clone()).collect()
}

/// A side that holds a plain file with this content.
fn file(contents: &[u8]) -> Option<EntryKind> {
    Some(EntryKind::File {
        size: contents.len() as u64,
        executable: false,
    })
}

fn read_side(repo: &dyn Repo, id: &WorkspaceId, p: &str, side: Side) -> Vec<u8> {
    let mut out = Vec::new();
    repo.read_side(id, &path(p), side)
        .unwrap_or_else(|e| panic!("reading the {side:?} side of {p} should succeed: {e}"))
        .read_to_end(&mut out)
        .expect("reading the side's stream should succeed");
    out
}

/// The sides of the one conflict `id` holds at `p`.
fn sides_at(repo: &dyn Repo, id: &WorkspaceId, p: &str) -> Sides {
    let state = repo.open_workspace(id).expect("state");
    let found = state.conflicts.iter().find(|c| c.path == path(p));
    found
        .unwrap_or_else(|| panic!("{p} should be conflicted"))
        .sides
        .clone()
        .unwrap_or_else(|| panic!("the conflict at {p} should come down to three sides"))
}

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
        conflicted(&rebased),
        [path(p)],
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
    assert_eq!(conflicted(&state), [path("shared.txt")]);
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
        conflicted(&again),
        [path("shared.txt")],
        "the conflict stays, and stays at one path, as the trunk moves on"
    );
    assert_eq!(
        names(repo, &bob, ""),
        ["bob.txt", "carol.txt", "more.txt", "shared.txt"]
    );
    let saved = write(repo, &bob, "unrelated.txt", b"still working");
    assert_eq!(conflicted(&saved), [path("shared.txt")]);
    assert_linear(&repo.trunk_log(usize::MAX).expect("log"));
}

pub(crate) fn a_conflict_keeps_what_each_side_held(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    land_file(repo.as_ref(), &alice, "shared.txt", b"where both began");
    land_file(repo.as_ref(), &alice, "clean.txt", b"nobody disagrees");
    repo.rebase(&bob).expect("rebase");
    collide(repo.as_ref(), &alice, &bob, "shared.txt");

    // The sides are in the workspace's state, and survive a restart.
    let repo = volumes.reopen(repo);
    let repo = repo.as_ref();
    let state = repo.open_workspace(&bob).expect("state");
    assert_eq!(
        state.conflicts,
        [Conflict {
            path: path("shared.txt"),
            sides: Some(Sides {
                base: file(b"where both began"),
                trunk: file(b"the winner's version"),
                incoming: file(b"the loser's version"),
            }),
        }]
    );
    assert_eq!(
        read_side(repo, &bob, "shared.txt", Side::Base),
        b"where both began"
    );
    assert_eq!(
        read_side(repo, &bob, "shared.txt", Side::Trunk),
        b"the winner's version"
    );
    assert_eq!(
        read_side(repo, &bob, "shared.txt", Side::Incoming),
        b"the loser's version"
    );
    assert!(
        matches!(
            repo.read_side(&bob, &path("clean.txt"), Side::Trunk),
            Err(RepoError::NotFound(_))
        ),
        "a path with no conflict has no sides to read"
    );
    assert!(matches!(
        repo.read_side(&ws("nobody", "here"), &path("shared.txt"), Side::Trunk),
        Err(RepoError::UnknownWorkspace(_))
    ));

    // The trunk moves on at the same path: only the trunk's side changes.
    land_file(repo, &alice, "shared.txt", b"the winner, again");
    repo.rebase(&bob).expect("rebase");
    assert_eq!(
        sides_at(repo, &bob, "shared.txt"),
        Sides {
            base: file(b"where both began"),
            trunk: file(b"the winner, again"),
            incoming: file(b"the loser's version"),
        }
    );
    assert_eq!(
        read_side(repo, &bob, "shared.txt", Side::Incoming),
        b"the loser's version"
    );
}

pub(crate) fn a_side_can_hold_nothing_or_a_link(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    for p in ["gone-here.txt", "gone-there.txt", "link.txt"] {
        land_file(repo, &alice, p, b"where both began");
    }
    repo.rebase(&bob).expect("rebase");

    // Bob: a new file, a removal, a change, and a file turned into a link.
    let edits = vec![
        write_edit("new.txt", b"bob made this"),
        Edit::Remove {
            path: path("gone-here.txt"),
        },
        write_edit("gone-there.txt", b"bob changed this"),
        Edit::Symlink {
            path: path("link.txt"),
            target: "elsewhere".to_owned(),
        },
    ];
    repo.apply(&bob, edits).expect("apply");
    repo.finish(&bob, "bob's side").expect("finish");

    // Alice, landing first: the same new file, a change, a removal, and an
    // executable file.
    let edits = vec![
        write_edit("new.txt", b"alice made this"),
        write_edit("gone-here.txt", b"alice changed this"),
        Edit::Remove {
            path: path("gone-there.txt"),
        },
        Edit::Write {
            path: path("link.txt"),
            contents: Box::new(Cursor::new(b"run me".to_vec())),
            executable: true,
        },
    ];
    repo.apply(&alice, edits).expect("apply");
    repo.finish(&alice, "alice's side").expect("finish");
    assert!(matches!(
        rebase_and_land(repo, &alice),
        LandOutcome::Landed { .. }
    ));

    let rebased = repo.rebase(&bob).expect("rebase");
    assert_eq!(
        conflicted(&rebased),
        [
            path("gone-here.txt"),
            path("gone-there.txt"),
            path("link.txt"),
            path("new.txt")
        ]
    );
    assert_eq!(
        sides_at(repo, &bob, "new.txt"),
        Sides {
            base: None,
            trunk: file(b"alice made this"),
            incoming: file(b"bob made this"),
        },
        "a path both sides created has no base"
    );
    assert_eq!(
        sides_at(repo, &bob, "gone-here.txt"),
        Sides {
            base: file(b"where both began"),
            trunk: file(b"alice changed this"),
            incoming: None,
        },
        "a removal is a side that holds nothing"
    );
    assert!(matches!(
        repo.read_side(&bob, &path("gone-here.txt"), Side::Incoming),
        Err(RepoError::NotFound(_))
    ));
    assert_eq!(
        sides_at(repo, &bob, "gone-there.txt"),
        Sides {
            base: file(b"where both began"),
            trunk: None,
            incoming: file(b"bob changed this"),
        }
    );
    assert_eq!(
        sides_at(repo, &bob, "link.txt"),
        Sides {
            base: file(b"where both began"),
            trunk: Some(EntryKind::File {
                size: 6,
                executable: true
            }),
            incoming: Some(EntryKind::Symlink {
                target: "elsewhere".to_owned()
            }),
        }
    );
    assert!(matches!(
        repo.read_side(&bob, &path("link.txt"), Side::Incoming),
        Err(RepoError::NotAFile(_))
    ));
    assert_eq!(read_side(repo, &bob, "link.txt", Side::Trunk), b"run me");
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
