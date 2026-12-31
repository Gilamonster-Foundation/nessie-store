//! Remove, mkdir, rmdir and rename, and paths that try to leave the spool.

mod common;

use common::{READ, WRITE, fixture, get, names, path, put};
use nessie_repo::Repo;
use nessie_workspace::{Error, Kind};

#[test]
fn removing_a_repository_file_hides_it_now_and_removes_it_on_flush() {
    let f = fixture();
    put(&f.mount, "d/a.txt", b"a");
    put(&f.mount, "d/b.txt", b"b");
    f.mount.flush().expect("flush");
    let before = f.ops();

    f.mount.remove(&path("d/a.txt")).expect("remove");
    assert!(matches!(
        f.mount.stat(&path("d/a.txt")),
        Err(Error::NotFound(_))
    ));
    assert_eq!(names(&f.mount, "d"), ["b.txt"]);
    assert!(matches!(
        f.mount.open_file(&path("d/a.txt"), READ),
        Err(Error::NotFound(_))
    ));
    assert_eq!(f.ops(), before, "a remove costs the repository nothing");
    assert!(f.in_repo("d/a.txt").is_some());

    f.mount.flush().expect("flush");
    assert_eq!(f.ops(), before + 1);
    assert_eq!(f.in_repo("d/a.txt"), None);
    assert_eq!(names(&f.mount, "d"), ["b.txt"]);
    assert!(matches!(
        f.mount.remove(&path("d/a.txt")),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        f.mount.remove(&path("d")),
        Err(Error::IsADirectory(_))
    ));
}

#[test]
fn removing_an_unflushed_file_never_reaches_the_repository() {
    let f = fixture();
    let before = f.ops();
    put(&f.mount, "a.txt", b"a");
    f.mount.remove(&path("a.txt")).expect("remove");
    assert!(names(&f.mount, "").is_empty());
    f.mount.flush().expect("flush");
    assert_eq!(f.ops(), before);
}

#[test]
fn a_removed_file_can_be_written_again() {
    let f = fixture();
    put(&f.mount, "a.txt", b"one");
    f.mount.flush().expect("flush");
    f.mount.remove(&path("a.txt")).expect("remove");
    put(&f.mount, "a.txt", b"two");
    assert_eq!(get(&f.mount, "a.txt"), b"two");
    f.mount.flush().expect("flush");
    assert_eq!(f.in_repo("a.txt").as_deref(), Some(&b"two"[..]));
    assert_eq!(get(&f.mount, "a.txt"), b"two");
}

#[test]
fn directories_are_made_filled_and_removed() {
    let f = fixture();
    f.mount.mkdir(&path("d")).expect("mkdir");
    assert_eq!(f.mount.stat(&path("d")).expect("stat").kind, Kind::Dir);
    assert_eq!(names(&f.mount, ""), ["d"]);
    assert!(matches!(f.mount.mkdir(&path("d")), Err(Error::Exists(_))));
    assert!(matches!(
        f.mount.mkdir(&path("x/y")),
        Err(Error::NotFound(_))
    ));
    f.mount.flush().expect("flush");
    assert_eq!(names(&f.mount, ""), ["d"], "an empty directory stays");

    put(&f.mount, "d/a.txt", b"a");
    assert!(matches!(f.mount.rmdir(&path("d")), Err(Error::NotEmpty(_))));
    f.mount.flush().expect("flush");
    assert!(matches!(f.mount.rmdir(&path("d")), Err(Error::NotEmpty(_))));
    assert!(matches!(
        f.mount.mkdir(&path("d/a.txt/e")),
        Err(Error::NotADirectory(_))
    ));
    assert!(matches!(
        f.mount.rmdir(&path("d/a.txt")),
        Err(Error::NotADirectory(_))
    ));

    // The repository forgets a directory with its last file. The mount does not.
    f.mount.remove(&path("d/a.txt")).expect("remove");
    f.mount.flush().expect("flush");
    assert_eq!(names(&f.mount, ""), ["d"]);
    f.mount.rmdir(&path("d")).expect("rmdir");
    assert!(names(&f.mount, "").is_empty());
    assert!(matches!(f.mount.rmdir(&path("d")), Err(Error::NotFound(_))));
    assert!(matches!(f.mount.rmdir(&path("")), Err(Error::Invalid(_))));
}

#[test]
fn removing_a_repository_directory_before_its_files_are_flushed_away() {
    let f = fixture();
    put(&f.mount, "d/a.txt", b"a");
    f.mount.flush().expect("flush");
    f.mount.remove(&path("d/a.txt")).expect("remove");
    f.mount.rmdir(&path("d")).expect("rmdir");
    assert!(names(&f.mount, "").is_empty());
    // The name is free again, and what the repository still holds under it
    // does not show through.
    f.mount.mkdir(&path("d")).expect("mkdir");
    assert!(names(&f.mount, "d").is_empty());
    put(&f.mount, "d/b.txt", b"b");
    f.mount.flush().expect("flush");
    assert_eq!(names(&f.mount, "d"), ["b.txt"]);
    assert_eq!(f.in_repo("d/a.txt"), None);
}

#[test]
fn a_save_by_temporary_file_and_rename_costs_one_flush() {
    let f = fixture();
    put(&f.mount, "doc.txt", b"old");
    f.mount.flush().expect("flush");
    let before = f.ops();

    put(&f.mount, ".doc.txt.tmp123", b"new");
    f.mount
        .rename(&path(".doc.txt.tmp123"), &path("doc.txt"))
        .expect("rename");
    assert_eq!(f.ops(), before, "nothing reaches the repository yet");
    assert_eq!(get(&f.mount, "doc.txt"), b"new");
    assert_eq!(names(&f.mount, ""), ["doc.txt"]);

    f.mount.flush().expect("flush");
    assert_eq!(f.ops(), before + 1);
    assert_eq!(f.in_repo("doc.txt").as_deref(), Some(&b"new"[..]));
    assert_eq!(f.in_repo(".doc.txt.tmp123"), None);
    let listed = f.repo.list(&f.id, &path("")).expect("list");
    assert_eq!(listed.len(), 1, "only the target is in the repository");
}

#[test]
fn a_repository_directory_is_renamed_with_everything_in_it() {
    let f = fixture();
    put(&f.mount, "d/a.txt", b"a");
    put(&f.mount, "d/sub/b.txt", b"b");
    f.mount.flush().expect("flush");
    put(&f.mount, "d/c.txt", b"c");
    put(&f.mount, "d/notes.txt~", b"backup");
    let open = f.mount.open_file(&path("d/open.txt"), WRITE).expect("open");

    f.mount.rename(&path("d"), &path("e")).expect("rename");
    assert_eq!(names(&f.mount, ""), ["e"]);
    assert_eq!(
        names(&f.mount, "e"),
        ["a.txt", "c.txt", "notes.txt~", "open.txt", "sub"]
    );
    assert_eq!(get(&f.mount, "e/sub/b.txt"), b"b");
    assert_eq!(get(&f.mount, "e/notes.txt~"), b"backup");
    assert!(matches!(f.mount.stat(&path("d")), Err(Error::NotFound(_))));

    // The handle follows the file to its new name.
    f.mount.write(open, 0, b"late").expect("write");
    f.mount.close(open).expect("close");
    f.mount.flush().expect("flush");
    assert_eq!(f.in_repo("e/a.txt").as_deref(), Some(&b"a"[..]));
    assert_eq!(f.in_repo("e/c.txt").as_deref(), Some(&b"c"[..]));
    assert_eq!(f.in_repo("e/open.txt").as_deref(), Some(&b"late"[..]));
    assert_eq!(f.in_repo("e/notes.txt~"), None);
    assert!(f.repo.entry(&f.id, &path("d")).is_err());
}

#[test]
fn a_rename_replaces_a_file_and_refuses_a_directory() {
    let f = fixture();
    put(&f.mount, "a.txt", b"a");
    put(&f.mount, "b.txt", b"b");
    put(&f.mount, "d/c.txt", b"c");
    f.mount.flush().expect("flush");

    f.mount
        .rename(&path("a.txt"), &path("b.txt"))
        .expect("rename");
    assert_eq!(names(&f.mount, ""), ["b.txt", "d"]);
    assert_eq!(get(&f.mount, "b.txt"), b"a");
    assert_eq!(f.in_repo("b.txt").as_deref(), Some(&b"a"[..]));

    f.mount
        .rename(&path("b.txt"), &path("b.txt"))
        .expect("same");
    assert!(matches!(
        f.mount.rename(&path("b.txt"), &path("d")),
        Err(Error::IsADirectory(_))
    ));
    assert!(matches!(
        f.mount.rename(&path("d"), &path("b.txt")),
        Err(Error::NotADirectory(_))
    ));
    assert!(matches!(
        f.mount.rename(&path("d"), &path("d/inside")),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        f.mount.rename(&path("missing"), &path("x")),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        f.mount.rename(&path("b.txt"), &path("no-dir/x")),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        f.mount.rename(&path(""), &path("x")),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn a_link_made_through_the_mount_leads_nowhere() {
    let f = fixture();
    f.mount.symlink(&path("link"), "/").expect("symlink");
    assert!(matches!(
        f.mount.stat(&path("link/etc")),
        Err(Error::NotADirectory(_))
    ));
    assert!(matches!(
        f.mount.open_file(&path("link/x"), WRITE),
        Err(Error::NotADirectory(_))
    ));
    assert!(matches!(
        f.mount.read_dir(&path("link")),
        Err(Error::NotADirectory(_))
    ));
}

/// A real link in the spool can only have been planted. Nothing goes through it.
#[cfg(unix)]
#[test]
fn a_real_link_planted_in_the_spool_is_never_followed() {
    let f = fixture();
    let outside = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(outside.path().join("secret"), b"s").expect("write");
    std::os::unix::fs::symlink(outside.path(), f.dir.path().join("upper/evil")).expect("plant");

    assert!(matches!(
        f.mount.stat(&path("evil/secret")),
        Err(Error::Invalid(_))
    ));
    assert!(f.mount.open_file(&path("evil/secret"), READ).is_err());
    assert!(f.mount.open_file(&path("evil/new"), WRITE).is_err());
    assert!(f.mount.mkdir(&path("evil/dir")).is_err());
    assert!(f.mount.remove(&path("evil/secret")).is_err());
    assert!(f.mount.rename(&path("evil/secret"), &path("got")).is_err());
    assert!(names(&f.mount, "").is_empty(), "it is not even listed");
    f.mount.flush().expect("flush");
    assert!(f.repo.list(&f.id, &path("")).expect("list").is_empty());
    let left: Vec<_> = std::fs::read_dir(outside.path()).expect("read").collect();
    assert_eq!(left.len(), 1, "nothing was made or removed outside");
}
