//! A volume that runs for a long time stays bounded: after thousands of
//! operations, one maintenance pass leaves a short log and a small set of
//! pinned commits, and every workspace still resumes.

mod common;

use common::TempDir;
use nessie_repo::{Edit, LandOutcome, Repo, WorkspaceId};
use nessie_repo_jj::{JjConfig, JjRepo};
use std::io::{Cursor, Read};
use std::path::Path;
use std::process::Command;

const CLIENTS: usize = 4;
const KEEP: usize = 100;
/// Saves per client in the long round and in the short one after it.
const LONG: usize = 320;
const SHORT: usize = 100;

fn ws(n: usize) -> WorkspaceId {
    WorkspaceId::new(&format!("user{n}"), "main").expect("valid workspace id")
}

fn save(repo: &JjRepo, id: &WorkspaceId, path: &str, contents: String) {
    let edit = Edit::Write {
        path: path.parse().expect("valid path"),
        contents: Box::new(Cursor::new(contents.into_bytes())),
        executable: false,
    };
    repo.apply(id, vec![edit]).expect("apply");
}

fn read(repo: &JjRepo, id: &WorkspaceId, path: &str) -> String {
    let mut out = String::new();
    repo.read(id, &path.parse().expect("valid path"))
        .expect("read")
        .read_to_string(&mut out)
        .expect("utf-8");
    out
}

fn ops(repo: &JjRepo) -> usize {
    repo.operations(usize::MAX).expect("operations").len()
}

/// How many commits jj pins in git under `refs/jj/keep/`.
fn pinned(git_dir: &Path) -> usize {
    let out = Command::new("git")
        .arg("-C")
        .arg(git_dir)
        .args(["for-each-ref", "--format=%(refname)", "refs/jj/keep/"])
        .output()
        .expect("run git");
    assert!(out.status.success(), "git for-each-ref failed");
    String::from_utf8_lossy(&out.stdout).lines().count()
}

/// Every client saves `saves` times, and lands every fifth save.
fn work(repo: &JjRepo, round: usize, saves: usize) {
    for n in 0..saves {
        for client in 0..CLIENTS {
            let id = ws(client);
            save(
                repo,
                &id,
                &format!("user{client}/notes.txt"),
                format!("{round}.{n}"),
            );
            if n % 5 == 4 {
                repo.finish(&id, &format!("user{client} round {round} save {n}"))
                    .expect("finish");
                repo.rebase(&id).expect("rebase");
                let trunk = repo.trunk().expect("trunk");
                let outcome = repo.land(&id, &trunk).expect("land");
                assert!(matches!(outcome, LandOutcome::Landed { .. }), "{outcome:?}");
            }
        }
    }
}

#[test]
fn thousands_of_operations_then_one_maintenance_pass_leave_a_bounded_volume() {
    if Command::new("git").arg("--version").output().is_err() {
        eprintln!("skipping: git is not on PATH");
        return;
    }
    let dir = TempDir::new("bounded");
    let repo = JjRepo::init(dir.path(), JjConfig::default()).expect("init");
    let git_dir = dir.path().join("git");
    for client in 0..CLIENTS {
        repo.open_workspace(&ws(client)).expect("open");
    }

    work(&repo, 1, LONG);
    let (ops_before, pinned_before) = (ops(&repo), pinned(&git_dir));
    assert!(
        ops_before >= 2000,
        "the run should be thousands of operations, was {ops_before}"
    );

    let pruned = repo.prune(KEEP).expect("prune");
    assert_eq!(pruned.operations, ops_before - KEEP);
    assert_eq!(
        ops(&repo),
        KEEP + 1,
        "the kept operations and the one that records the pruning"
    );
    let pinned_first = pinned(&git_dir);
    assert!(
        pinned_first < pinned_before / 2,
        "{pinned_first} of {pinned_before} pins left"
    );

    // More work must not leave more behind than the first time:
    // what stays is what the kept operations reach, not what ever happened.
    work(&repo, 2, SHORT);
    repo.prune(KEEP).expect("prune");
    assert_eq!(ops(&repo), KEEP + 1);
    let pinned_second = pinned(&git_dir);
    eprintln!(
        "operations {ops_before}; pinned {pinned_before} -> {pinned_first} -> {pinned_second}"
    );
    assert!(
        pinned_second <= pinned_first + CLIENTS,
        "pins grew from {pinned_first} to {pinned_second} over a second round"
    );

    // Every workspace resumes after a restart, on the trunk it landed.
    drop(repo);
    let repo = JjRepo::open(dir.path(), JjConfig::default()).expect("open");
    let trunk = repo.trunk().expect("trunk");
    assert_eq!(
        repo.trunk_log(usize::MAX).expect("log").len(),
        1 + CLIENTS * (LONG + SHORT) / 5
    );
    for client in 0..CLIENTS {
        repo.open_workspace(&ws(client)).expect("resume");
        let workspace = repo.rebase(&ws(client)).expect("rebase");
        assert_eq!(workspace.base, trunk, "it follows the trunk");
        assert!(workspace.conflicts.is_empty());
        assert!(workspace.pending.is_none());
        for other in 0..CLIENTS {
            assert_eq!(
                read(&repo, &ws(client), &format!("user{other}/notes.txt")),
                format!("2.{}", SHORT - 1)
            );
        }
    }
}
