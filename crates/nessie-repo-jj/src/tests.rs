//! Checks that have to look inside a volume.

#[path = "../tests/common/mod.rs"]
mod common;

use crate::JjConfig;
use crate::edit::Staged;
use crate::tree::three_sides;
use crate::volume::Volume;
use common::TempDir;
use jj_lib::backend::{CommitId, CopyId, FileId, TreeValue};
use jj_lib::merge::Merge;
use nessie_repo::{LandOutcome, WorkspaceId};
use std::collections::HashSet;

fn write(path: &str, data: &[u8]) -> Vec<Staged> {
    vec![Staged::Write {
        path: path.parse().expect("valid path"),
        data: data.to_vec(),
        executable: false,
    }]
}

fn ws(login: &str) -> WorkspaceId {
    WorkspaceId::new(login, "w").expect("valid id")
}

/// A commit jj still counts as a head is kept for ever. Every step that
/// replaces a commit must leave the old one behind: after saves, a fold, a
/// landing and a rebase that conflicts, the heads are the working copies.
#[test]
fn only_working_copies_are_heads() {
    let dir = TempDir::new("heads");
    pollster::block_on(async {
        let mut volume = Volume::init(dir.path().to_owned(), JjConfig::default())
            .await
            .expect("init");
        let (alice, bob) = (ws("alice"), ws("bob"));
        volume.open_workspace(&alice).await.expect("open");
        volume.open_workspace(&bob).await.expect("open");
        for (file, description) in [("one", "first"), ("shared", "folded")] {
            volume.apply(&bob, write(file, b"bob")).await.expect("save");
            volume.finish(&bob, description).await.expect("finish");
        }
        volume
            .apply(&alice, write("shared", b"alice"))
            .await
            .expect("save");
        volume.finish(&alice, "alice").await.expect("finish");
        let trunk = crate::volume::commit_id(&volume.trunk().expect("trunk"));
        let landed = volume.land(&alice, &trunk).await.expect("land");
        assert!(matches!(landed, LandOutcome::Landed { .. }));
        let rebased = volume.rebase(&bob).await.expect("rebase");
        assert_eq!(rebased.conflicts.len(), 1);
        volume
            .apply(&bob, write("shared", b"both"))
            .await
            .expect("save");
        volume.finish(&bob, "resolved").await.expect("finish");

        let view = volume.repo.view();
        let working_copies: HashSet<_> = view.wc_commit_ids().values().cloned().collect();
        assert_eq!(working_copies.len(), 2);
        assert_eq!(*view.heads(), working_copies);
    });
}

#[test]
fn the_repository_is_loaded_again_every_reopen_every_operations() {
    let dir = TempDir::new("reload");
    let config = JjConfig {
        reopen_every: 3,
        ..JjConfig::default()
    };
    pollster::block_on(async {
        let mut volume = Volume::init(dir.path().to_owned(), config)
            .await
            .expect("init");
        let alice = ws("alice");
        volume.open_workspace(&alice).await.expect("open");
        volume.apply(&alice, write("a", b"1")).await.expect("save");
        assert_eq!(volume.committed, 2, "two operations on this loaded copy");
        let finished = volume.finish(&alice, "third").await.expect("finish");
        assert_eq!(
            volume.committed, 0,
            "the third operation loaded a fresh copy"
        );
        let saved = volume.apply(&alice, write("a", b"2")).await.expect("save");
        assert_eq!(volume.committed, 1);
        assert_eq!(saved.pending, finished.pending, "the workspace carried on");
    });
}

fn file(byte: u8) -> Option<TreeValue> {
    Some(TreeValue::File {
        id: FileId::new(vec![byte; 20]),
        executable: false,
        copy_id: CopyId::placeholder(),
    })
}

/// The sides are told apart by the trunk's value, wherever jj keeps it, and
/// a conflict that is not a base, the trunk and one incoming change has no
/// three sides to report.
#[test]
fn a_conflict_comes_down_to_three_sides_or_to_none() {
    let (base, trunk, incoming, other) = (file(1), file(2), file(3), file(4));
    let sides = Some([base.clone(), trunk.clone(), incoming.clone()]);
    let first = Merge::from_vec(vec![trunk.clone(), base.clone(), incoming.clone()]);
    assert_eq!(three_sides(&first, &trunk), sides);
    let second = Merge::from_vec(vec![incoming.clone(), base.clone(), trunk.clone()]);
    assert_eq!(
        three_sides(&second, &trunk),
        sides,
        "the trunk added second"
    );
    let removed = Merge::from_vec(vec![trunk.clone(), base.clone(), None]);
    assert_eq!(
        three_sides(&removed, &trunk),
        Some([base.clone(), trunk.clone(), None]),
        "an incoming removal"
    );

    assert_eq!(
        three_sides(&first, &other),
        None,
        "the trunk's value is on neither side"
    );
    let five = Merge::from_vec(vec![
        trunk.clone(),
        base.clone(),
        incoming.clone(),
        base.clone(),
        other,
    ]);
    assert_eq!(three_sides(&five, &trunk), None, "more than three sides");
    let submodule = Some(TreeValue::GitSubmodule(CommitId::new(vec![9; 20])));
    let unstorable = Merge::from_vec(vec![trunk.clone(), base, submodule]);
    assert_eq!(
        three_sides(&unstorable, &trunk),
        None,
        "a side a volume cannot hold"
    );
}
