//! Suites for reading and editing a workspace's working copy.

use crate::Volumes;
use crate::support::{kind, names, op_count, path, read, write, write_edit, ws};
use nessie_repo::{Edit, EntryKind, RepoError, RepoPath};
use std::io::{Cursor, Read};

/// Files, executables and links read back as written. Directories appear as the
/// parents of what was written, and listings are ordered by name.
pub(crate) fn written_files_read_back(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let id = ws("alice", "laptop");
    repo.open_workspace(&id).expect("open");
    repo.apply(
        &id,
        vec![
            write_edit("notes/b.txt", b"bee"),
            write_edit("notes/a.txt", b""),
            Edit::Write {
                path: path("bin/run"),
                contents: Box::new(Cursor::new(b"#!/bin/sh\n".to_vec())),
                executable: true,
            },
            Edit::Symlink {
                path: path("latest"),
                target: "notes/b.txt".to_owned(),
            },
            write_edit("notes/deep/er/c.bin", &[0, 159, 146, 150, 255]),
        ],
    )
    .expect("a batch of writes should succeed");

    assert_eq!(read(repo, &id, "notes/b.txt"), b"bee");
    assert_eq!(
        read(repo, &id, "notes/a.txt"),
        b"",
        "an empty file reads back empty"
    );
    assert_eq!(
        read(repo, &id, "notes/deep/er/c.bin"),
        [0, 159, 146, 150, 255],
        "bytes that are not UTF-8 read back exactly"
    );
    assert_eq!(
        kind(repo, &id, "notes/b.txt"),
        EntryKind::File {
            size: 3,
            executable: false
        }
    );
    assert_eq!(
        kind(repo, &id, "bin/run"),
        EntryKind::File {
            size: 10,
            executable: true
        }
    );
    assert_eq!(
        kind(repo, &id, "latest"),
        EntryKind::Symlink {
            target: "notes/b.txt".to_owned()
        }
    );
    assert_eq!(kind(repo, &id, "notes/deep"), EntryKind::Dir);
    let root = repo.entry(&id, &RepoPath::root()).expect("the root exists");
    assert_eq!((root.name.as_str(), root.kind), ("", EntryKind::Dir));
    assert_eq!(
        repo.entry(&id, &path("notes/b.txt")).expect("entry").name,
        "b.txt",
        "an entry is named by its last component"
    );

    assert_eq!(names(repo, &id, ""), ["bin", "latest", "notes"]);
    assert_eq!(names(repo, &id, "notes"), ["a.txt", "b.txt", "deep"]);
    let listed = repo.list(&id, &path("notes")).expect("list");
    assert_eq!(
        listed[1].kind,
        EntryKind::File {
            size: 3,
            executable: false
        }
    );
    assert_eq!(listed[2].kind, EntryKind::Dir);

    // A reader is a snapshot of the file as it was when opened.
    let mut reader = repo.read(&id, &path("notes/b.txt")).expect("read");
    write(repo, &id, "notes/b.txt", b"changed");
    let mut seen = Vec::new();
    reader.read_to_end(&mut seen).expect("read the snapshot");
    assert_eq!(seen, b"bee", "an open reader does not see a later save");

    assert!(matches!(
        repo.read(&id, &path("missing")),
        Err(RepoError::NotFound(_))
    ));
    assert!(matches!(
        repo.entry(&id, &path("notes/missing")),
        Err(RepoError::NotFound(_))
    ));
    assert!(matches!(
        repo.read(&id, &path("notes")),
        Err(RepoError::NotAFile(_))
    ));
    assert!(
        matches!(repo.read(&id, &path("latest")), Err(RepoError::NotAFile(_))),
        "a link is not followed"
    );
    assert!(matches!(
        repo.list(&id, &path("missing")),
        Err(RepoError::NotFound(_))
    ));
    assert!(matches!(
        repo.list(&id, &path("notes/b.txt")),
        Err(RepoError::NotADirectory(_))
    ));
    assert!(matches!(
        repo.read(&ws("nobody", "none"), &path("notes/b.txt")),
        Err(RepoError::UnknownWorkspace(_))
    ));
}

/// What one workspace saves, no other workspace sees, and neither does the trunk.
pub(crate) fn workspaces_are_isolated(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    let before = repo.trunk_log(10).expect("log");

    write(repo, &alice, "a.txt", b"from alice");
    write(repo, &bob, "b.txt", b"from bob");

    assert_eq!(names(repo, &alice, ""), ["a.txt"]);
    assert_eq!(names(repo, &bob, ""), ["b.txt"]);
    assert!(matches!(
        repo.read(&bob, &path("a.txt")),
        Err(RepoError::NotFound(_))
    ));
    assert_eq!(
        repo.trunk_log(10).expect("log"),
        before,
        "saving into a working copy does not touch the trunk"
    );
    // Two workspaces of one login are as separate as two logins.
    let alice2 = ws("alice", "phone");
    repo.open_workspace(&alice2).expect("open");
    assert!(names(repo, &alice2, "").is_empty());
}

/// Remove and rename act on a file or on a directory with everything under it.
pub(crate) fn remove_and_rename_move_whole_subtrees(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let id = ws("alice", "laptop");
    repo.open_workspace(&id).expect("open");
    repo.apply(
        &id,
        vec![
            write_edit("docs/one.md", b"1"),
            write_edit("docs/sub/two.md", b"2"),
            write_edit("docs-old", b"not inside docs"),
            write_edit("tmp/x", b"x"),
            write_edit("tmp/y/z", b"z"),
            write_edit("keep", b"k"),
        ],
    )
    .expect("seed");

    repo.apply(&id, vec![Edit::Remove { path: path("tmp") }])
        .expect("removing a directory removes its subtree");
    assert_eq!(names(repo, &id, ""), ["docs", "docs-old", "keep"]);

    repo.apply(
        &id,
        vec![Edit::Rename {
            from: path("docs"),
            to: path("archive/2026"),
        }],
    )
    .expect("renaming a directory moves its subtree");
    assert_eq!(names(repo, &id, ""), ["archive", "docs-old", "keep"]);
    assert_eq!(names(repo, &id, "archive/2026"), ["one.md", "sub"]);
    assert_eq!(read(repo, &id, "archive/2026/sub/two.md"), b"2");
    assert_eq!(
        read(repo, &id, "docs-old"),
        b"not inside docs",
        "a sibling whose name starts the same is not part of the directory"
    );

    // The save an editor makes: write a temporary file, rename it over the target.
    repo.apply(
        &id,
        vec![
            write_edit("keep.tmp", b"k2"),
            Edit::Rename {
                from: path("keep.tmp"),
                to: path("keep"),
            },
        ],
    )
    .expect("renaming over a file replaces it");
    assert_eq!(read(repo, &id, "keep"), b"k2");
    assert!(matches!(
        repo.entry(&id, &path("keep.tmp")),
        Err(RepoError::NotFound(_))
    ));

    repo.apply(&id, vec![Edit::Remove { path: path("keep") }])
        .expect("removing a file");
    assert_eq!(names(repo, &id, ""), ["archive", "docs-old"]);
}

/// An edit the tree cannot hold is refused with a typed error, and a refused
/// batch leaves the working copy and the operation log as they were.
pub(crate) fn bad_edits_are_refused_and_change_nothing(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let id = ws("alice", "laptop");
    repo.open_workspace(&id).expect("open");
    repo.apply(
        &id,
        vec![write_edit("dir/file", b"f"), write_edit("plain", b"p")],
    )
    .expect("seed");
    let before = repo.open_workspace(&id).expect("state");
    let ops = op_count(repo);

    type Check = fn(&RepoError) -> bool;
    let cases: Vec<(&str, Edit, Check)> = vec![
        ("write over a directory", write_edit("dir", b"x"), |e| {
            matches!(e, RepoError::NotAFile(_))
        }),
        ("write under a file", write_edit("plain/child", b"x"), |e| {
            matches!(e, RepoError::NotADirectory(_))
        }),
        (
            "remove nothing",
            Edit::Remove {
                path: path("missing"),
            },
            |e| matches!(e, RepoError::NotFound(_)),
        ),
        (
            "remove the root",
            Edit::Remove {
                path: RepoPath::root(),
            },
            |e| matches!(e, RepoError::InvalidPath(_)),
        ),
        (
            "rename nothing",
            Edit::Rename {
                from: path("missing"),
                to: path("there"),
            },
            |e| matches!(e, RepoError::NotFound(_)),
        ),
        (
            "rename a file onto a directory",
            Edit::Rename {
                from: path("plain"),
                to: path("dir"),
            },
            |e| matches!(e, RepoError::NotAFile(_)),
        ),
        (
            "rename a directory onto a file",
            Edit::Rename {
                from: path("dir"),
                to: path("plain"),
            },
            |e| matches!(e, RepoError::NotADirectory(_)),
        ),
        (
            "rename a directory into itself",
            Edit::Rename {
                from: path("dir"),
                to: path("dir/inner"),
            },
            |e| matches!(e, RepoError::InvalidPath(_)),
        ),
    ];
    for (what, bad, is_expected) in cases {
        // A good edit first, so the refusal has something to roll back.
        let result = repo.apply(&id, vec![write_edit("extra", b"must not stay"), bad]);
        match result {
            Err(e) if is_expected(&e) => {}
            other => panic!("{what}: wrong result {other:?}"),
        }
        assert_eq!(
            repo.open_workspace(&id).expect("state"),
            before,
            "{what}: a refused batch changes nothing"
        );
        assert!(
            matches!(repo.entry(&id, &path("extra")), Err(RepoError::NotFound(_))),
            "{what}: the earlier edit of a refused batch is rolled back"
        );
        assert_eq!(op_count(repo), ops, "{what}: a refused batch is not logged");
    }

    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("the spool went away"))
        }
    }
    let result = repo.apply(
        &id,
        vec![Edit::Write {
            path: path("unreadable"),
            contents: Box::new(Broken),
            executable: false,
        }],
    );
    assert!(
        matches!(result, Err(RepoError::Io(_))),
        "content that cannot be read is an Io error, got {result:?}"
    );
    assert_eq!(repo.open_workspace(&id).expect("state"), before);

    assert!(matches!(
        repo.apply(&ws("nobody", "none"), vec![write_edit("a", b"a")]),
        Err(RepoError::UnknownWorkspace(_))
    ));
}

/// A save rewrites the working copy: same change, new commit. A save that
/// changes no content is not a save at all.
pub(crate) fn saving_rewrites_the_working_copy_in_place(volumes: &dyn Volumes) {
    let repo = volumes.create();
    let repo = repo.as_ref();
    let id = ws("alice", "laptop");
    let opened = repo.open_workspace(&id).expect("open");

    let saved = write(repo, &id, "a.txt", b"one");
    assert_eq!(
        saved.working_copy.change, opened.working_copy.change,
        "a save keeps the working copy's change id"
    );
    assert_ne!(
        saved.working_copy.commit, opened.working_copy.commit,
        "a save gives the working copy a new commit id"
    );
    assert_eq!(saved.base, opened.base);
    assert_eq!(saved.pending, None);
    assert_eq!(saved, repo.open_workspace(&id).expect("state"));

    let ops = op_count(repo);
    let same = write(repo, &id, "a.txt", b"one");
    assert_eq!(same, saved, "saving identical content changes nothing");
    assert_eq!(
        repo.apply(&id, Vec::new()).expect("an empty batch"),
        saved,
        "an empty batch changes nothing"
    );
    assert_eq!(
        op_count(repo),
        ops,
        "a save that changes nothing is not logged"
    );
}
