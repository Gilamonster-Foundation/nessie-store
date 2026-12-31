//! A case the shared suite leaves open, pinned here for this implementation:
//! one side makes a path a file while the other puts files under it.

use nessie_repo::{Conflict, Edit, EntryKind, LandOutcome, Repo, RepoPath, Sides, WorkspaceId};
use nessie_repo_mem::MemRepo;
use std::io::Cursor;

fn write(repo: &MemRepo, id: &WorkspaceId, path: &str, description: &str) {
    let edit = Edit::Write {
        path: path.parse().expect("valid path"),
        contents: Box::new(Cursor::new(b"x".to_vec())),
        executable: false,
    };
    repo.apply(id, vec![edit]).expect("apply");
    repo.finish(id, description).expect("finish");
}

#[test]
fn a_file_against_a_directory_is_one_conflict_in_a_well_formed_tree() {
    let repo = MemRepo::new();
    let alice = WorkspaceId::new("alice", "laptop").expect("valid id");
    let bob = WorkspaceId::new("bob", "desk").expect("valid id");
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    write(&repo, &bob, "a/inner.txt", "a is a directory");
    write(&repo, &alice, "a", "a is a file");
    let trunk = repo.trunk().expect("trunk");
    assert!(matches!(
        repo.land(&alice, &trunk).expect("land"),
        LandOutcome::Landed { .. }
    ));

    let rebased = repo.rebase(&bob).expect("rebase");
    let a: RepoPath = "a".parse().expect("valid path");
    assert_eq!(
        rebased.conflicts,
        [Conflict {
            path: a.clone(),
            sides: Some(Sides {
                base: None,
                trunk: Some(EntryKind::File {
                    size: 1,
                    executable: false
                }),
                incoming: Some(EntryKind::Dir),
            }),
        }],
        "the directory is a side of the conflict"
    );
    let root = repo.list(&bob, &RepoPath::root()).expect("list");
    assert_eq!(
        root.len(),
        1,
        "the path appears once, not as a file and a directory"
    );
    assert_eq!(root[0].kind, EntryKind::Conflict);
    assert_eq!(
        repo.entry(&bob, &a).expect("entry").kind,
        EntryKind::Conflict
    );
}
