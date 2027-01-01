//! Cases the shared suite leaves open, pinned here for this implementation,
//! and how a volume is created and opened.

mod common;

use common::TempDir;
use nessie_repo::{
    Conflict, Edit, EntryKind, LandOutcome, Repo, RepoError, RepoPath, Side, Sides, WorkspaceId,
};
use nessie_repo_jj::{JjConfig, JjRepo};
use std::io::Cursor;

fn ws(login: &str) -> WorkspaceId {
    WorkspaceId::new(login, "w").expect("valid id")
}

fn path(p: &str) -> RepoPath {
    p.parse().expect("valid path")
}

fn write(repo: &JjRepo, id: &WorkspaceId, p: &str, contents: &[u8]) {
    let edit = Edit::Write {
        path: path(p),
        contents: Box::new(Cursor::new(contents.to_vec())),
        executable: false,
    };
    repo.apply(id, vec![edit]).expect("apply");
}

/// Both write `p` and finish. `winner` lands, `loser` is rebased onto it.
fn collide(repo: &JjRepo, winner: &WorkspaceId, loser: &WorkspaceId, files: &[&str]) {
    for file in files {
        write(repo, loser, file, b"the loser's");
        write(repo, winner, file, b"the winner's");
    }
    repo.finish(loser, "lose").expect("finish");
    repo.finish(winner, "win").expect("finish");
    let trunk = repo.trunk().expect("trunk");
    let landed = repo.land(winner, &trunk).expect("land");
    assert!(matches!(landed, LandOutcome::Landed { .. }), "{landed:?}");
    repo.rebase(loser).expect("rebase");
}

/// The paths the workspace holds a conflict at.
fn conflicts(repo: &JjRepo, id: &WorkspaceId) -> Vec<RepoPath> {
    let state = repo.open_workspace(id).expect("state");
    state.conflicts.into_iter().map(|c| c.path).collect()
}

#[test]
fn a_volume_is_created_once_and_opened_only_if_it_exists() {
    let dir = TempDir::new("create");
    let missing = JjRepo::open(dir.path(), JjConfig::default());
    assert!(
        matches!(missing, Err(RepoError::Backend(_))),
        "opening a directory with no volume is an error"
    );
    let repo = JjRepo::init(dir.path(), JjConfig::default()).expect("init");
    let again = JjRepo::init(dir.path(), JjConfig::default());
    assert!(
        matches!(again, Err(RepoError::Backend(_))),
        "creating a volume over a volume is an error"
    );
    repo.open_workspace(&ws("alice")).expect("open");
    let operations = repo.operations(usize::MAX).expect("operations");
    drop(repo);

    let other_trunk = JjConfig {
        trunk: "release".to_owned(),
        ..JjConfig::default()
    };
    assert!(
        matches!(
            JjRepo::open(dir.path(), other_trunk),
            Err(RepoError::Backend(_))
        ),
        "a volume is opened by the trunk it was created with"
    );
    let repo = JjRepo::open(dir.path(), JjConfig::default()).expect("open");
    assert_eq!(
        repo.operations(usize::MAX).expect("operations"),
        operations,
        "opening a volume records nothing"
    );
}

/// The shared suite does not ask what happens to a conflict that is moved.
/// Here it moves with its sides.
#[test]
fn a_conflict_moves_with_a_rename() {
    let dir = TempDir::new("move");
    let repo = JjRepo::init(dir.path(), JjConfig::default()).expect("init");
    let (alice, bob) = (ws("alice"), ws("bob"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    write(&repo, &bob, "docs/clean.txt", b"untouched by alice");
    collide(&repo, &alice, &bob, &["top.txt", "docs/inner.txt"]);
    let at = |paths: &[&str]| -> Vec<RepoPath> { paths.iter().map(|p| path(p)).collect() };
    assert_eq!(conflicts(&repo, &bob), at(&["docs/inner.txt", "top.txt"]));
    assert_eq!(
        repo.entry(&bob, &path("docs")).expect("entry").kind,
        EntryKind::Dir,
        "a directory that holds a conflict is still a directory"
    );

    let renames = vec![
        Edit::Rename {
            from: path("top.txt"),
            to: path("moved.txt"),
        },
        Edit::Rename {
            from: path("docs"),
            to: path("archive/docs"),
        },
    ];
    repo.apply(&bob, renames).expect("rename");
    assert_eq!(
        conflicts(&repo, &bob),
        at(&["archive/docs/inner.txt", "moved.txt"])
    );
    let names: Vec<String> = repo
        .list(&bob, &path("archive/docs"))
        .expect("list")
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(names, ["clean.txt", "inner.txt"]);
    assert!(matches!(
        repo.entry(&bob, &path("top.txt")),
        Err(RepoError::NotFound(_))
    ));
    assert!(matches!(
        repo.read(&bob, &path("moved.txt")),
        Err(RepoError::Conflicted(_))
    ));
}

/// One side makes a path a file while the other puts files under it.
#[test]
fn a_file_against_a_directory_is_one_conflict_in_a_well_formed_tree() {
    let dir = TempDir::new("clash");
    let repo = JjRepo::init(dir.path(), JjConfig::default()).expect("init");
    let (alice, bob) = (ws("alice"), ws("bob"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    write(&repo, &bob, "a/inner.txt", b"a is a directory");
    repo.finish(&bob, "a is a directory").expect("finish");
    write(&repo, &alice, "a", b"a is a file");
    repo.finish(&alice, "a is a file").expect("finish");
    let trunk = repo.trunk().expect("trunk");
    repo.land(&alice, &trunk).expect("land");

    let rebased = repo.rebase(&bob).expect("rebase");
    assert_eq!(
        rebased.conflicts,
        [Conflict {
            path: path("a"),
            sides: Some(Sides {
                base: None,
                trunk: Some(EntryKind::File {
                    size: 11,
                    executable: false
                }),
                incoming: Some(EntryKind::Dir),
            }),
        }],
        "the directory is a side of the conflict"
    );
    assert!(matches!(
        repo.read_side(&bob, &path("a"), Side::Incoming),
        Err(RepoError::NotAFile(_))
    ));
    assert!(matches!(
        repo.read_side(&bob, &path("a"), Side::Base),
        Err(RepoError::NotFound(_))
    ));
    let root = repo.list(&bob, &RepoPath::root()).expect("list");
    assert_eq!(
        root.len(),
        1,
        "the path appears once, not as a file and a directory"
    );
    assert_eq!(root[0].kind, EntryKind::Conflict);
    assert!(matches!(
        repo.entry(&bob, &path("a/inner.txt")),
        Err(RepoError::NotFound(_))
    ));
    let under = repo.apply(
        &bob,
        vec![Edit::Symlink {
            path: path("a/other"),
            target: "x".to_owned(),
        }],
    );
    assert!(
        matches!(under, Err(RepoError::NotADirectory(_))),
        "nothing is written under a conflicted path, got {under:?}"
    );

    // Saving a file over the path settles it for the file.
    write(&repo, &bob, "a", b"a file after all");
    assert!(conflicts(&repo, &bob).is_empty());
    assert_eq!(
        repo.entry(&bob, &path("a")).expect("entry").kind,
        EntryKind::File {
            size: 16,
            executable: false
        }
    );
}
