//! Flushing: batching, ignored files, failures, recovery and isolation.

mod common;

use common::{WRITE, fixture, get, id, mount, names, path, put};
use nessie_repo::Repo;
use nessie_workspace::{Error, Kind, SetAttrs};
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[test]
fn many_files_are_one_operation_and_an_empty_flush_is_none() {
    let f = fixture();
    let before = f.ops();
    f.mount.flush().expect("flush");
    assert_eq!(f.ops(), before, "nothing to do, nothing called");

    for n in 0..50 {
        put(&f.mount, &format!("dir{}/file{n}.txt", n % 5), b"content");
    }
    f.mount.symlink(&path("link"), "dir0").expect("symlink");
    assert_eq!(f.ops(), before, "writes stay in the spool");
    f.mount.flush().expect("flush");
    assert_eq!(f.ops(), before + 1);
    assert_eq!(
        f.in_repo("dir4/file49.txt").as_deref(),
        Some(&b"content"[..])
    );
    assert_eq!(names(&f.mount, "").len(), 6);

    f.mount.flush().expect("flush");
    assert_eq!(f.ops(), before + 1);
}

#[test]
fn built_in_ignored_names_are_usable_listed_and_never_committed() {
    let f = fixture();
    let ignored = [
        ".DS_Store",
        "._photo.jpg",
        ".Spotlight-V100",
        ".Trashes",
        ".fseventsd",
        ".TemporaryItems",
        ".apdisk",
        ".nfs000000000001",
        ".notes.txt.swp",
        ".notes.txt.swx",
        "notes.txt~",
        "~$report.docx",
        ".#notes.txt",
        "4913",
    ];
    for name in ignored {
        put(&f.mount, name, b"debris");
        put(&f.mount, &format!("sub/{name}"), b"debris");
    }
    put(&f.mount, "notes.txt", b"kept");
    let before = f.ops();
    f.mount.flush().expect("flush");
    assert_eq!(f.ops(), before + 1);

    let listed = f.repo.list(&f.id, &path("")).expect("list");
    assert_eq!(listed.len(), 1, "only notes.txt was committed: {listed:?}");
    for name in ignored {
        assert_eq!(get(&f.mount, name), b"debris", "{name} is still usable");
        assert!(
            names(&f.mount, "").iter().any(|n| n == name),
            "{name} is listed"
        );
        assert_eq!(f.in_repo(name), None, "{name} must not be committed");
    }
    assert_eq!(
        names(&f.mount, "sub").len(),
        ignored.len(),
        "a directory of only ignored files stays in the spool"
    );
    assert_eq!(f.mount.stat(&path("sub")).expect("stat").kind, Kind::Dir);

    // Ignored files stay ignored on every later flush, and can be removed.
    f.mount.flush().expect("flush");
    assert_eq!(f.ops(), before + 1);
    f.mount.remove(&path("4913")).expect("remove");
    assert!(matches!(
        f.mount.stat(&path("4913")),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn gitignore_patterns_apply_with_git_semantics() {
    let f = fixture();
    put(&f.mount, ".gitignore", b"*.log\n/build/\n!keep.log\n");
    put(&f.mount, "a.log", b"x");
    put(&f.mount, "keep.log", b"x");
    put(&f.mount, "build/out.bin", b"x");
    put(&f.mount, "src/build/main.rs", b"x");
    put(&f.mount, "src/deep/b.log", b"x");
    put(&f.mount, "src/a.rs", b"x");
    f.mount.flush().expect("flush");
    assert_eq!(f.in_repo("a.log"), None);
    assert_eq!(f.in_repo("build/out.bin"), None);
    assert_eq!(f.in_repo("src/deep/b.log"), None);
    assert!(f.in_repo(".gitignore").is_some());
    assert!(
        f.in_repo("keep.log").is_some(),
        "re-included by a later line"
    );
    assert!(
        f.in_repo("src/build/main.rs").is_some(),
        "/build/ is anchored"
    );
    assert!(f.in_repo("src/a.rs").is_some());
    assert_eq!(get(&f.mount, "build/out.bin"), b"x");
    assert_eq!(names(&f.mount, "build"), ["out.bin"]);

    // The file is now in the repository and still read from there. A nested
    // one, not flushed yet, adds to it and can take a pattern back.
    put(&f.mount, "src/.gitignore", b"*.tmp\n!b.log\n");
    put(&f.mount, "src/x.tmp", b"x");
    put(&f.mount, "x.tmp", b"x");
    put(&f.mount, "src/b.log", b"x");
    put(&f.mount, "c.log", b"x");
    f.mount.flush().expect("flush");
    assert_eq!(f.in_repo("src/x.tmp"), None);
    assert_eq!(f.in_repo("c.log"), None);
    assert!(
        f.in_repo("x.tmp").is_some(),
        "the nested file covers only src"
    );
    assert!(f.in_repo("src/b.log").is_some(), "the nearest file decides");
}

#[test]
fn a_tracked_file_that_matches_an_ignore_pattern_still_flushes() {
    let f = fixture();
    put(&f.mount, "data.log", b"one");
    put(&f.mount, "vendor/lib.rs", b"one");
    f.mount.flush().expect("flush");
    put(&f.mount, ".gitignore", b"*.log\nvendor/\n");
    f.mount.flush().expect("flush");

    put(&f.mount, "data.log", b"two");
    put(&f.mount, "other.log", b"x");
    put(&f.mount, "vendor/lib.rs", b"two");
    put(&f.mount, "vendor/new.rs", b"x");
    f.mount.flush().expect("flush");
    assert_eq!(f.in_repo("data.log").as_deref(), Some(&b"two"[..]));
    assert_eq!(f.in_repo("vendor/lib.rs").as_deref(), Some(&b"two"[..]));
    assert_eq!(f.in_repo("other.log"), None);
    assert_eq!(f.in_repo("vendor/new.rs"), None);
    assert_eq!(names(&f.mount, "vendor"), ["lib.rs", "new.rs"]);
}

#[test]
fn a_file_open_for_writing_is_not_flushed() {
    let f = fixture();
    put(&f.mount, "done.txt", b"done");
    let handle = f.mount.open_file(&path("busy.txt"), WRITE).expect("open");
    f.mount.write(handle, 0, b"half").expect("write");
    f.mount.flush().expect("flush");
    assert!(f.in_repo("done.txt").is_some());
    assert_eq!(f.in_repo("busy.txt"), None);

    f.mount.write(handle, 4, b" whole").expect("write");
    f.mount.close(handle).expect("close");
    f.mount.flush().expect("flush");
    assert_eq!(f.in_repo("busy.txt").as_deref(), Some(&b"half whole"[..]));
}

#[test]
fn a_file_written_while_the_flush_runs_is_not_lost() {
    let f = fixture();
    put(&f.mount, "a.txt", b"one");
    put(&f.mount, "b.txt", b"b");
    let again = Arc::clone(&f.mount);
    *f.repo.after_apply.lock().expect("step lock") =
        Some(Box::new(move || put(&again, "a.txt", b"two")));

    f.mount.flush().expect("flush");
    assert_eq!(f.in_repo("a.txt").as_deref(), Some(&b"one"[..]));
    assert_eq!(get(&f.mount, "a.txt"), b"two", "the newer save is served");
    assert!(f.dir.path().join("upper/a.txt").exists());
    assert!(!f.dir.path().join("upper/b.txt").exists());

    f.mount.flush().expect("flush");
    assert_eq!(f.in_repo("a.txt").as_deref(), Some(&b"two"[..]));
}

#[test]
fn a_failed_apply_leaves_the_spool_as_it_was() {
    let f = fixture();
    put(&f.mount, "old.txt", b"old");
    f.mount.flush().expect("flush");
    put(&f.mount, "a.txt", b"a");
    f.mount.symlink(&path("link"), "a.txt").expect("symlink");
    f.mount.remove(&path("old.txt")).expect("remove");
    let before = f.ops();

    f.repo.fail_apply.store(true, Ordering::SeqCst);
    assert!(matches!(f.mount.flush(), Err(Error::Repo(_))));
    assert_eq!(f.ops(), before);
    assert_eq!(names(&f.mount, ""), ["a.txt", "link"]);
    assert_eq!(get(&f.mount, "a.txt"), b"a");
    assert!(f.dir.path().join("upper/a.txt").exists());
    assert!(f.dir.path().join("gone/old.txt").exists());

    f.repo.fail_apply.store(false, Ordering::SeqCst);
    f.mount.flush().expect("flush");
    assert_eq!(f.ops(), before + 1);
    assert_eq!(f.in_repo("a.txt").as_deref(), Some(&b"a"[..]));
    assert_eq!(f.in_repo("old.txt"), None);
    assert_eq!(names(&f.mount, ""), ["a.txt", "link"]);
}

#[test]
fn a_second_mount_over_the_spool_carries_on() {
    let f = fixture();
    put(&f.mount, "old.txt", b"old");
    put(&f.mount, "kept.txt", b"kept");
    f.mount.flush().expect("flush");

    put(&f.mount, "new.txt", b"new");
    put(&f.mount, "run.sh", b"#!/bin/sh\n");
    let exec = SetAttrs {
        executable: Some(true),
        ..SetAttrs::default()
    };
    f.mount.set_attrs(&path("run.sh"), exec).expect("chmod");
    f.mount.symlink(&path("link"), "new.txt").expect("symlink");
    f.mount.mkdir(&path("empty")).expect("mkdir");
    put(&f.mount, "notes.txt~", b"backup");
    f.mount.remove(&path("old.txt")).expect("remove");
    let before = f.ops();

    let again = f.remount();
    assert_eq!(f.ops(), before, "taking a spool over changes nothing");
    assert_eq!(
        names(&again, ""),
        [
            "empty",
            "kept.txt",
            "link",
            "new.txt",
            "notes.txt~",
            "run.sh"
        ]
    );
    assert_eq!(get(&again, "new.txt"), b"new");
    assert!(again.stat(&path("run.sh")).expect("stat").executable);
    assert_eq!(
        again.read_link(&path("link")).expect("read_link"),
        "new.txt"
    );
    assert!(matches!(
        again.stat(&path("old.txt")),
        Err(Error::NotFound(_))
    ));

    again.flush().expect("flush");
    assert_eq!(f.ops(), before + 1);
    assert_eq!(f.in_repo("new.txt").as_deref(), Some(&b"new"[..]));
    assert_eq!(f.in_repo("old.txt"), None);
    assert_eq!(f.in_repo("notes.txt~"), None);
    assert_eq!(
        names(&again, ""),
        [
            "empty",
            "kept.txt",
            "link",
            "new.txt",
            "notes.txt~",
            "run.sh"
        ]
    );
}

#[test]
fn two_workspaces_on_one_repository_do_not_see_each_other() {
    let f = fixture();
    let bob_dir = tempfile::TempDir::new().expect("temp dir");
    let bob = mount(&f.repo, &id("bob"), bob_dir.path());

    put(&f.mount, "alice.txt", b"a");
    put(&bob, "bob.txt", b"b");
    assert_eq!(names(&f.mount, ""), ["alice.txt"]);
    assert_eq!(names(&bob, ""), ["bob.txt"]);

    f.mount.flush().expect("flush");
    bob.flush().expect("flush");
    assert_eq!(names(&f.mount, ""), ["alice.txt"]);
    assert_eq!(names(&bob, ""), ["bob.txt"]);
    assert!(matches!(
        bob.stat(&path("alice.txt")),
        Err(Error::NotFound(_))
    ));
    assert_eq!(f.in_repo("bob.txt"), None);
}

#[test]
fn two_handles_write_two_files_at_once() {
    let f = fixture();
    let writers: Vec<_> = ["a.txt", "b.txt"]
        .into_iter()
        .map(|name| {
            let mount = Arc::clone(&f.mount);
            std::thread::spawn(move || {
                let handle = mount.open_file(&path(name), WRITE).expect("open");
                for n in 0..200u64 {
                    mount
                        .write(handle, n * 4, &name.as_bytes()[..4])
                        .expect("write");
                }
                mount.close(handle).expect("close");
            })
        })
        .collect();
    for writer in writers {
        writer.join().expect("writer");
    }
    f.mount.flush().expect("flush");
    assert_eq!(f.in_repo("a.txt"), Some(b"a.tx".repeat(200)));
    assert_eq!(f.in_repo("b.txt"), Some(b"b.tx".repeat(200)));
}
