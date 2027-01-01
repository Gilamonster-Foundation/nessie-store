//! Suites for reading commits: what differs between two, and a file in one.

use crate::Volumes;
use crate::support::{land_file, op_count, path, rebase_and_land, trunk, write, write_edit, ws};
use nessie_repo::{CommitId, Edit, EntryKind, Repo, RepoError};
use std::io::{Cursor, Read};

/// A diff as `(path, what is there now)`, a file as its size and a `*` if it
/// is executable.
fn diff(repo: &dyn Repo, from: Option<&CommitId>, to: &CommitId) -> Vec<(String, Option<String>)> {
    repo.diff(from, to)
        .expect("diff should succeed")
        .into_iter()
        .map(|delta| {
            let now = delta.now.map(|kind| match kind {
                EntryKind::File { size, executable } => {
                    format!("{size}{}", if executable { "*" } else { "" })
                }
                EntryKind::Symlink { target } => format!("-> {target}"),
                EntryKind::Dir => "dir".to_owned(),
                EntryKind::Conflict => "conflict".to_owned(),
            });
            (delta.path.to_string(), now)
        })
        .collect()
}

/// Shorthand for the expected side of [`diff`].
fn deltas(expected: &[(&str, Option<&str>)]) -> Vec<(String, Option<String>)> {
    expected
        .iter()
        .map(|(path, now)| ((*path).to_owned(), now.map(str::to_owned)))
        .collect()
}

pub(crate) fn a_diff_names_every_path_that_differs(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let id = ws("alice", "laptop");
    repo.open_workspace(&id).expect("open");
    let empty = trunk(repo);
    assert_eq!(diff(repo, None, &empty), [], "a new volume holds nothing");

    repo.apply(
        &id,
        vec![
            write_edit("a/b/deep.txt", b"deep"),
            write_edit("a.txt", b"one"),
            write_edit("gone.txt", b"gone"),
            write_edit("mode.sh", b"run"),
            write_edit("old.txt", b"moved"),
            Edit::Symlink {
                path: path("link"),
                target: "a.txt".to_owned(),
            },
        ],
    )
    .expect("apply");
    repo.finish(&id, "first").expect("finish");
    rebase_and_land(repo, &id);
    let first = trunk(repo);
    let all = deltas(&[
        ("a.txt", Some("3")),
        ("a/b/deep.txt", Some("4")),
        ("gone.txt", Some("4")),
        ("link", Some("-> a.txt")),
        ("mode.sh", Some("3")),
        ("old.txt", Some("5")),
    ]);
    assert_eq!(diff(repo, None, &first), all, "without a from, everything");
    assert_eq!(diff(repo, Some(&empty), &first), all, "in path order");
    assert_eq!(diff(repo, Some(&first), &first), []);

    let ops = op_count(repo);
    let saved = repo
        .apply(
            &id,
            vec![
                // Same length, other bytes.
                write_edit("a.txt", b"two"),
                Edit::Remove {
                    path: path("gone.txt"),
                },
                Edit::Write {
                    path: path("mode.sh"),
                    contents: Box::new(Cursor::new(b"run".to_vec())),
                    executable: true,
                },
                Edit::Rename {
                    from: path("old.txt"),
                    to: path("new.txt"),
                },
            ],
        )
        .expect("apply");
    assert_eq!(
        diff(repo, Some(&first), &saved.working_copy.commit),
        deltas(&[
            ("a.txt", Some("3")),
            ("gone.txt", None),
            ("mode.sh", Some("3*")),
            ("new.txt", Some("5")),
            ("old.txt", None),
        ]),
        "a working copy can be named, and what did not change is not listed"
    );
    assert_eq!(op_count(repo), ops + 1, "a diff is not an operation");
}

pub(crate) fn a_diff_reports_files_not_directories(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let id = ws("alice", "laptop");
    repo.open_workspace(&id).expect("open");
    let file = land_file(repo, &id, "x", b"file");

    let remove = Edit::Remove { path: path("x") };
    repo.apply(&id, vec![remove, write_edit("x/inside.txt", b"in")])
        .expect("apply");
    repo.finish(&id, "a directory in its place")
        .expect("finish");
    rebase_and_land(repo, &id);
    let dir = trunk(repo);

    assert_eq!(
        diff(repo, Some(&file), &dir),
        deltas(&[("x", None), ("x/inside.txt", Some("2"))]),
        "the file is gone, and the directory is what is in it"
    );
    assert_eq!(
        diff(repo, Some(&dir), &file),
        deltas(&[("x", Some("4")), ("x/inside.txt", None)]),
        "and the other way round"
    );
}

pub(crate) fn a_commit_reads_the_same_after_the_trunk_moves(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let id = ws("alice", "laptop");
    repo.open_workspace(&id).expect("open");
    let one = land_file(repo, &id, "dir/a.txt", b"one");
    let two = land_file(repo, &id, "dir/a.txt", b"two");
    write(repo, &id, "dir/a.txt", b"three");

    for (commit, expected) in [(&one, b"one"), (&two, b"two")] {
        let mut text = Vec::new();
        repo.read_at(commit, &path("dir/a.txt"))
            .expect("read_at")
            .read_to_end(&mut text)
            .expect("read");
        assert_eq!(text, expected);
    }
    assert!(matches!(
        repo.read_at(&one, &path("dir")),
        Err(RepoError::NotAFile(_))
    ));
    assert!(matches!(
        repo.read_at(&one, &path("none.txt")),
        Err(RepoError::NotFound(_))
    ));
}

pub(crate) fn an_unknown_commit_is_refused(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let known = trunk(repo);
    // Ids as long as a real one, one that is shorter, and one that is nothing.
    let long = known.as_bytes().len();
    for bytes in [vec![0xab; long], vec![0; long], vec![1, 2, 3], Vec::new()] {
        let unknown = CommitId::from_bytes(bytes);
        let refused = |result: Result<(), RepoError>| {
            assert!(
                matches!(&result, Err(RepoError::UnknownCommit(id)) if *id == unknown),
                "{unknown:?} gave {result:?}"
            );
        };
        refused(repo.diff(None, &unknown).map(drop));
        refused(repo.diff(Some(&unknown), &known).map(drop));
        refused(repo.read_at(&unknown, &path("a.txt")).map(drop));
    }
}
