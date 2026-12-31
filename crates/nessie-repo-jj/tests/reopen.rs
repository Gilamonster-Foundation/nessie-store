//! Loading the repository again from disk every few operations changes nothing
//! a caller can see.

mod common;

use common::TempDir;
use nessie_repo::{Edit, LandOutcome, Repo, WorkspaceId};
use nessie_repo_jj::{JjConfig, JjRepo};
use std::io::{Cursor, Read};
use std::path::Path;

fn write(repo: &JjRepo, id: &WorkspaceId, path: &str, contents: &[u8]) {
    let edit = Edit::Write {
        path: path.parse().expect("valid path"),
        contents: Box::new(Cursor::new(contents.to_vec())),
        executable: false,
    };
    repo.apply(id, vec![edit]).expect("apply");
}

fn read(repo: &JjRepo, id: &WorkspaceId, path: &str) -> Vec<u8> {
    let mut data = Vec::new();
    repo.read(id, &path.parse().expect("valid path"))
        .expect("read")
        .read_to_end(&mut data)
        .expect("read to the end");
    data
}

/// What a caller can see that does not depend on when it was made: every id
/// holds a timestamp, so two runs never share one.
#[derive(Debug, PartialEq)]
struct Seen {
    trunk: Vec<(String, String)>,
    operations: Vec<String>,
    workspaces: Vec<(String, bool, usize)>,
    files: Vec<Vec<u8>>,
}

/// Twenty-odd operations: five landings by one workspace, while another holds
/// a pending change, a draft, and from the second landing on a conflict.
fn scenario(dir: &Path, reopen_every: usize) -> Seen {
    let config = JjConfig {
        reopen_every,
        ..JjConfig::default()
    };
    let repo = JjRepo::init(dir, config).expect("init");
    let alice = WorkspaceId::new("alice", "laptop").expect("valid id");
    let bob = WorkspaceId::new("bob", "desk").expect("valid id");
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    write(&repo, &bob, "round1.txt", b"bob's round 1");
    repo.finish(&bob, "bob's pending work").expect("finish");
    write(&repo, &bob, "draft.txt", b"draft");

    for round in 0..5 {
        let file = format!("round{round}.txt");
        write(&repo, &alice, &file, file.as_bytes());
        repo.finish(&alice, &file).expect("finish");
        repo.rebase(&alice).expect("rebase");
        let trunk = repo.trunk().expect("trunk");
        let outcome = repo.land(&alice, &trunk).expect("land");
        assert!(matches!(outcome, LandOutcome::Landed { .. }), "{outcome:?}");
        repo.rebase(&bob).expect("rebase");
    }

    let log = repo.trunk_log(usize::MAX).expect("log");
    assert_eq!(log.len(), 6, "the first commit and five landings");
    for pair in log.windows(2) {
        assert_eq!(pair[0].parents, [pair[1].id.clone()], "the trunk is a line");
    }
    assert_eq!(log[0].id, repo.trunk().expect("trunk"));
    let resumed = repo.open_workspace(&bob).expect("resume");
    assert_eq!(resumed.base, log[0].id, "bob was carried onto the trunk");

    let operations = repo.operations(usize::MAX).expect("operations");
    let workspaces = repo.workspaces().expect("workspaces");
    Seen {
        trunk: log.into_iter().map(|c| (c.author, c.description)).collect(),
        operations: operations.into_iter().map(|op| op.description).collect(),
        workspaces: workspaces
            .into_iter()
            .map(|w| (w.id.to_string(), w.pending.is_some(), w.conflicts.len()))
            .collect(),
        files: vec![
            read(&repo, &alice, "round4.txt"),
            read(&repo, &bob, "round0.txt"),
            read(&repo, &bob, "draft.txt"),
        ],
    }
}

#[test]
fn reloading_every_few_operations_changes_nothing() {
    let dir = TempDir::new("reopen");
    let never = scenario(&dir.path().join("never"), 0);
    let often = scenario(&dir.path().join("often"), 3);
    assert!(
        never.operations.len() > 20,
        "the scenario runs many times more operations than the reload interval"
    );
    assert_eq!(
        never.workspaces,
        [
            ("alice/laptop".to_owned(), false, 0),
            ("bob/desk".to_owned(), true, 1)
        ],
        "bob still holds his pending change, conflicted at round1.txt"
    );
    assert_eq!(
        often, never,
        "a volume that reloads sees what one that never does sees"
    );
}
