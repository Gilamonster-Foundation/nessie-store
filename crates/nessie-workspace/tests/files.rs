//! Open, read, write and attributes, before and after a flush.

mod common;

use common::{READ, WRITE, epoch, fixture, get, names, path, put};
use nessie_repo::{EntryKind, Repo};
use nessie_workspace::{Error, Handle, Kind, Mount, OpenFlags, SetAttrs};
use std::sync::atomic::Ordering;
use std::time::Duration;

#[test]
fn a_mount_is_send_and_sync() {
    fn check<T: Send + Sync>() {}
    check::<Mount>();
}

#[test]
fn a_file_reads_back_before_and_after_a_flush() {
    let f = fixture();
    put(&f.mount, "notes/a.txt", b"hello");
    assert_eq!(get(&f.mount, "notes/a.txt"), b"hello");
    assert_eq!(f.in_repo("notes/a.txt"), None, "not flushed yet");
    let attrs = f.mount.stat(&path("notes/a.txt")).expect("stat");
    assert_eq!((attrs.kind, attrs.size), (Kind::File, 5));

    f.mount.flush().expect("flush");
    assert_eq!(f.in_repo("notes/a.txt").as_deref(), Some(&b"hello"[..]));
    assert_eq!(get(&f.mount, "notes/a.txt"), b"hello");
    assert_eq!(names(&f.mount, ""), ["notes"]);
    assert_eq!(names(&f.mount, "notes"), ["a.txt"]);
    assert!(
        !f.dir.path().join("upper/notes").exists(),
        "what was flushed leaves the spool"
    );
}

#[test]
fn a_repository_file_is_edited_in_place_and_appended_to() {
    let f = fixture();
    put(&f.mount, "a.txt", b"hello world");
    f.mount.flush().expect("flush");

    let rw = OpenFlags {
        read: true,
        write: true,
        ..OpenFlags::default()
    };
    let handle = f.mount.open_file(&path("a.txt"), rw).expect("open");
    assert_eq!(f.mount.read(handle, 6, 5).expect("read"), b"world");
    f.mount.write(handle, 0, b"HELLO").expect("write");
    f.mount.fsync(handle).expect("fsync");
    f.mount.close(handle).expect("close");
    assert_eq!(get(&f.mount, "a.txt"), b"HELLO world");

    let append = OpenFlags {
        append: true,
        ..OpenFlags::default()
    };
    let handle = f.mount.open_file(&path("a.txt"), append).expect("open");
    f.mount
        .write(handle, 0, b"!")
        .expect("append ignores the offset");
    f.mount.close(handle).expect("close");
    assert_eq!(get(&f.mount, "a.txt"), b"HELLO world!");

    assert_eq!(f.in_repo("a.txt").as_deref(), Some(&b"hello world"[..]));
    f.mount.flush().expect("flush");
    assert_eq!(f.in_repo("a.txt").as_deref(), Some(&b"HELLO world!"[..]));
}

#[test]
fn set_attrs_truncates_and_extends() {
    let f = fixture();
    put(&f.mount, "a.txt", b"hello world");
    f.mount.flush().expect("flush");
    let size = |size| SetAttrs {
        size: Some(size),
        ..SetAttrs::default()
    };

    f.mount
        .set_attrs(&path("a.txt"), size(5))
        .expect("truncate");
    assert_eq!(get(&f.mount, "a.txt"), b"hello");
    assert_eq!(f.mount.stat(&path("a.txt")).expect("stat").size, 5);
    f.mount.set_attrs(&path("a.txt"), size(7)).expect("extend");
    assert_eq!(get(&f.mount, "a.txt"), b"hello\0\0");

    f.mount.flush().expect("flush");
    assert_eq!(f.in_repo("a.txt").as_deref(), Some(&b"hello\0\0"[..]));
    assert!(matches!(
        f.mount.set_attrs(&path(""), size(0)),
        Err(Error::IsADirectory(_))
    ));
    assert!(matches!(
        f.mount.set_attrs(&path("missing"), size(0)),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn the_executable_bit_survives_a_flush_and_a_copy_up() {
    let f = fixture();
    put(&f.mount, "run.sh", b"#!/bin/sh\n");
    let exec = SetAttrs {
        executable: Some(true),
        ..SetAttrs::default()
    };
    f.mount.set_attrs(&path("run.sh"), exec).expect("chmod");
    assert!(f.mount.stat(&path("run.sh")).expect("stat").executable);
    f.mount.flush().expect("flush");
    let entry = f.repo.entry(&f.id, &path("run.sh")).expect("entry");
    assert!(matches!(
        entry.kind,
        EntryKind::File {
            executable: true,
            ..
        }
    ));

    let append = OpenFlags {
        append: true,
        ..OpenFlags::default()
    };
    let handle = f.mount.open_file(&path("run.sh"), append).expect("open");
    f.mount.write(handle, 0, b"true\n").expect("write");
    f.mount.close(handle).expect("close");
    assert!(f.mount.stat(&path("run.sh")).expect("stat").executable);
    f.mount.flush().expect("flush");
    let entry = f.repo.entry(&f.id, &path("run.sh")).expect("entry");
    assert_eq!(
        entry.kind,
        EntryKind::File {
            size: 15,
            executable: true
        }
    );
}

#[test]
fn a_read_handle_reads_the_repository_once() {
    let f = fixture();
    put(&f.mount, "a.txt", b"0123456789");
    f.mount.flush().expect("flush");
    let before = f.repo.reads.load(Ordering::SeqCst);

    let handle = f.mount.open_file(&path("a.txt"), READ).expect("open");
    assert_eq!(f.mount.read(handle, 0, 4).expect("read"), b"0123");
    assert_eq!(f.mount.read(handle, 4, 4).expect("read"), b"4567");
    assert_eq!(f.mount.read(handle, 2, 100).expect("read"), b"23456789");
    assert_eq!(f.mount.read(handle, 10, 4).expect("read at the end"), b"");
    assert_eq!(f.mount.read(handle, 99, 4).expect("read past the end"), b"");
    assert_eq!(f.repo.reads.load(Ordering::SeqCst), before + 1);

    // The handle is a snapshot: a later save does not change what it reads.
    put(&f.mount, "a.txt", b"new");
    f.mount.flush().expect("flush");
    assert_eq!(f.mount.read(handle, 0, 4).expect("read"), b"0123");
    f.mount.close(handle).expect("close");
}

#[test]
fn open_refuses_what_the_flags_do_not_allow() {
    let f = fixture();
    put(&f.mount, "a.txt", b"x");
    f.mount.mkdir(&path("d")).expect("mkdir");
    let exclusive = OpenFlags {
        exclusive: true,
        ..WRITE
    };
    assert!(matches!(
        f.mount.open_file(&path("a.txt"), exclusive),
        Err(Error::Exists(_))
    ));
    f.mount.flush().expect("flush");
    assert!(matches!(
        f.mount.open_file(&path("a.txt"), exclusive),
        Err(Error::Exists(_))
    ));
    let fresh = f.mount.open_file(&path("b.txt"), exclusive).expect("new");
    f.mount.close(fresh).expect("close");

    assert!(matches!(
        f.mount.open_file(&path("missing"), READ),
        Err(Error::NotFound(_))
    ));
    let no_create = OpenFlags {
        write: true,
        ..OpenFlags::default()
    };
    assert!(matches!(
        f.mount.open_file(&path("missing"), no_create),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        f.mount.open_file(&path("no-dir/a"), WRITE),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        f.mount.open_file(&path("a.txt/under"), WRITE),
        Err(Error::NotADirectory(_))
    ));
    for dir in ["", "d"] {
        assert!(matches!(
            f.mount.open_file(&path(dir), READ),
            Err(Error::IsADirectory(_))
        ));
    }
}

#[test]
fn a_handle_does_only_what_it_was_opened_for() {
    let f = fixture();
    put(&f.mount, "a.txt", b"x");
    let reader = f.mount.open_file(&path("a.txt"), READ).expect("open");
    assert!(matches!(
        f.mount.write(reader, 0, b"y"),
        Err(Error::Invalid(_))
    ));
    let writer = f.mount.open_file(&path("a.txt"), WRITE).expect("open");
    assert!(matches!(f.mount.read(writer, 0, 1), Err(Error::Invalid(_))));
    f.mount.close(reader).expect("close");
    f.mount.close(writer).expect("close");
    assert!(matches!(f.mount.close(writer), Err(Error::Invalid(_))));
    assert!(matches!(
        f.mount.read(Handle(999), 0, 1),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn a_time_stays_the_same_across_a_flush() {
    let f = fixture();
    put(&f.mount, "old.txt", b"old");
    f.mount.flush().expect("flush");
    let restarted = f.remount();
    assert_eq!(
        restarted.stat(&path("old.txt")).expect("stat").mtime,
        epoch(),
        "a file this mount never wrote reports the mount's own time"
    );
    assert_eq!(restarted.stat(&path("")).expect("stat").mtime, epoch());

    put(&f.mount, "a.txt", b"hello");
    let saved = epoch() + Duration::from_secs(77);
    let time = SetAttrs {
        mtime: Some(saved),
        ..SetAttrs::default()
    };
    f.mount.set_attrs(&path("a.txt"), time).expect("set time");
    assert_eq!(f.mount.stat(&path("a.txt")).expect("stat").mtime, saved);
    f.mount.flush().expect("flush");
    assert_eq!(f.mount.stat(&path("a.txt")).expect("stat").mtime, saved);
    let listed = f.mount.read_dir(&path("")).expect("read_dir");
    assert_eq!(listed[0].attrs.mtime, saved);

    // A time set on a file the repository already holds costs no copy.
    let later = SetAttrs {
        mtime: Some(saved + Duration::from_secs(1)),
        ..SetAttrs::default()
    };
    f.mount.set_attrs(&path("a.txt"), later).expect("set time");
    assert!(!f.dir.path().join("upper/a.txt").exists());
    assert_eq!(
        f.mount.stat(&path("a.txt")).expect("stat").mtime,
        saved + Duration::from_secs(1)
    );

    // Opening for writing copies the file up, and does not move its time.
    let rw = OpenFlags {
        write: true,
        ..OpenFlags::default()
    };
    let handle = f.mount.open_file(&path("a.txt"), rw).expect("open");
    f.mount.close(handle).expect("close");
    assert!(f.dir.path().join("upper/a.txt").exists());
    assert_eq!(
        f.mount.stat(&path("a.txt")).expect("stat").mtime,
        saved + Duration::from_secs(1)
    );
}

#[test]
fn a_symlink_goes_round() {
    let f = fixture();
    f.mount
        .symlink(&path("link"), "../target dir/x")
        .expect("symlink");
    assert_eq!(
        f.mount.read_link(&path("link")).expect("read_link"),
        "../target dir/x"
    );
    let attrs = f.mount.stat(&path("link")).expect("stat");
    assert_eq!((attrs.kind, attrs.size), (Kind::Symlink, 15));
    assert!(matches!(
        f.mount.symlink(&path("link"), "elsewhere"),
        Err(Error::Exists(_))
    ));
    assert!(matches!(
        f.mount.open_file(&path("link"), READ),
        Err(Error::Invalid(_))
    ));
    assert!(
        f.dir
            .path()
            .join("upper/link")
            .symlink_metadata()
            .expect("in upper")
            .is_file(),
        "the spool never holds a real link"
    );

    f.mount.flush().expect("flush");
    let entry = f.repo.entry(&f.id, &path("link")).expect("entry");
    assert_eq!(
        entry.kind,
        EntryKind::Symlink {
            target: "../target dir/x".to_owned()
        }
    );
    assert_eq!(
        f.mount.read_link(&path("link")).expect("read_link"),
        "../target dir/x"
    );
    assert_eq!(
        f.mount.stat(&path("link")).expect("stat").kind,
        Kind::Symlink
    );

    put(&f.mount, "plain", b"x");
    assert!(matches!(
        f.mount.read_link(&path("plain")),
        Err(Error::Invalid(_))
    ));
    f.mount.remove(&path("link")).expect("remove");
    f.mount.flush().expect("flush");
    assert!(f.repo.entry(&f.id, &path("link")).is_err());
}
