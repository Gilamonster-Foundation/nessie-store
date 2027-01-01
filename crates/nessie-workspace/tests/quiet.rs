//! The quiet period, and a conflicted path. Time is a value the test passes
//! in: nothing here sleeps.

mod common;

use common::{READ, WRITE, fixture, get, id, mount, names, path, put};
use nessie_repo::{EntryKind, LandOutcome, Repo};
use nessie_workspace::{Error, Kind};
use std::time::{Duration, Instant};

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// The description the newest operation was finished with.
fn last_description(f: &common::Fixture) -> String {
    let newest = f.repo.operations(1).expect("operations").remove(0);
    let (_, description) = newest.description.split_once(": ").expect("a finish");
    description.to_owned()
}

#[test]
fn a_quiet_period_ends_in_a_flush_and_a_finish() {
    let f = fixture();
    let t0 = Instant::now();
    put(&f.mount, "b.txt", b"b");
    put(&f.mount, "dir/a.txt", b"a");
    put(&f.mount, "notes.txt~", b"ignored");
    let before = f.ops();

    assert!(f.mount.tick(t0).expect("tick").is_none());
    assert!(f.mount.tick(t0 + secs(119)).expect("tick").is_none());
    assert_eq!(
        f.ops(),
        before,
        "nothing happens before the quiet period ends"
    );

    let finished = f
        .mount
        .tick(t0 + secs(120))
        .expect("tick")
        .expect("finished");
    assert_eq!(f.ops(), before + 2, "one apply and one finish");
    assert!(finished.pending.is_some());
    assert_eq!(
        last_description(&f),
        "2 file(s) changed\n\nb.txt\ndir/a.txt"
    );
    assert_eq!(f.in_repo("b.txt").as_deref(), Some(&b"b"[..]));

    // Nothing changed since: no flush, no second finish, however long it is.
    assert!(f.mount.tick(t0 + secs(121)).expect("tick").is_none());
    assert!(f.mount.tick(t0 + secs(1000)).expect("tick").is_none());
    assert_eq!(f.ops(), before + 2);
}

#[test]
fn a_write_starts_the_quiet_period_again() {
    let f = fixture();
    let t0 = Instant::now();
    put(&f.mount, "a.txt", b"one");
    assert!(f.mount.tick(t0).expect("tick").is_none());
    put(&f.mount, "a.txt", b"two");
    assert!(f.mount.tick(t0 + secs(100)).expect("tick").is_none());
    assert!(f.mount.tick(t0 + secs(219)).expect("tick").is_none());
    assert_eq!(f.in_repo("a.txt"), None);
    assert!(f.mount.tick(t0 + secs(220)).expect("tick").is_some());
    assert_eq!(f.in_repo("a.txt").as_deref(), Some(&b"two"[..]));
}

#[test]
fn removes_and_renames_are_described_too() {
    let f = fixture();
    let t0 = Instant::now();
    put(&f.mount, "a.txt", b"a");
    put(&f.mount, "b.txt", b"b");
    f.mount.tick(t0).expect("tick");
    f.mount
        .tick(t0 + secs(120))
        .expect("tick")
        .expect("finished");
    let trunk = f.repo.trunk().expect("trunk");
    f.repo.land(&f.id, &trunk).expect("land");

    f.mount.remove(&path("a.txt")).expect("remove");
    f.mount
        .rename(&path("b.txt"), &path("c.txt"))
        .expect("rename");
    f.mount.tick(t0 + secs(200)).expect("tick");
    f.mount
        .tick(t0 + secs(320))
        .expect("tick")
        .expect("finished");
    assert_eq!(
        last_description(&f),
        "3 file(s) changed\n\na.txt\nb.txt\nc.txt"
    );
}

/// Finder saves through a temporary file beside the real one. When a flush
/// falls between the two, the commit message of 0.5.0 counted both.
#[test]
fn a_file_that_came_and_went_is_not_described() {
    let f = fixture();
    let t0 = Instant::now();
    put(&f.mount, "hello.md.sb-1", b"text");
    f.mount.flush().expect("flush");
    f.mount
        .rename(&path("hello.md.sb-1"), &path("hello.md"))
        .expect("rename");
    f.mount.tick(t0).expect("tick");
    f.mount
        .tick(t0 + secs(120))
        .expect("tick")
        .expect("finished");
    assert_eq!(last_description(&f), "1 file(s) changed\n\nhello.md");
}

/// The second finish folds into the first change and replaces its message, so
/// the message has to cover both.
#[test]
fn a_description_covers_the_change_it_is_folded_into() {
    let f = fixture();
    let t0 = Instant::now();
    for (name, at) in [("a.txt", 0), ("b.txt", 200)] {
        put(&f.mount, name, b"x");
        f.mount.tick(t0 + secs(at)).expect("tick");
        f.mount
            .tick(t0 + secs(at + 120))
            .expect("tick")
            .expect("finished");
    }
    assert_eq!(last_description(&f), "2 file(s) changed\n\na.txt\nb.txt");
}

#[test]
fn a_long_description_names_forty_paths_and_counts_the_rest() {
    let f = fixture();
    let t0 = Instant::now();
    for n in 0..45 {
        put(&f.mount, &format!("f{n:02}"), b"x");
    }
    f.mount.tick(t0).expect("tick");
    f.mount
        .tick(t0 + secs(120))
        .expect("tick")
        .expect("finished");
    let description = last_description(&f);
    let lines: Vec<&str> = description.lines().collect();
    assert_eq!(lines.len(), 43);
    assert_eq!(lines[0], "45 file(s) changed");
    assert_eq!((lines[1], lines[2], lines[41]), ("", "f00", "f39"));
    assert_eq!(lines[42], "... and 5 more");
}

#[test]
fn a_tick_does_not_flush_a_file_that_is_open_for_writing() {
    let f = fixture();
    let t0 = Instant::now();
    put(&f.mount, "done.txt", b"done");
    let handle = f.mount.open_file(&path("busy.txt"), WRITE).expect("open");
    f.mount.write(handle, 0, b"half").expect("write");
    f.mount.tick(t0).expect("tick");
    f.mount
        .tick(t0 + secs(120))
        .expect("tick")
        .expect("finished");
    assert_eq!(last_description(&f), "1 file(s) changed\n\ndone.txt");
    assert_eq!(f.in_repo("busy.txt"), None);
    assert_eq!(get(&f.mount, "busy.txt"), b"half");

    // Closing it counts as the last write: a quiet period later it is finished.
    f.mount.close(handle).expect("close");
    assert!(f.mount.tick(t0 + secs(130)).expect("tick").is_none());
    f.mount
        .tick(t0 + secs(250))
        .expect("tick")
        .expect("finished");
    // The first change has not landed, so the second is folded into it.
    assert_eq!(
        last_description(&f),
        "2 file(s) changed\n\nbusy.txt\ndone.txt"
    );
    assert_eq!(f.in_repo("busy.txt").as_deref(), Some(&b"half"[..]));
}

#[test]
fn a_restart_between_the_flush_and_the_finish_still_finishes() {
    let f = fixture();
    put(&f.mount, "a.txt", b"a");
    f.mount.flush().expect("flush");
    put(&f.mount, "b.txt", b"b");
    let before = f.ops();

    let again = f.remount();
    let t0 = Instant::now();
    assert!(again.tick(t0).expect("tick").is_none());
    again.tick(t0 + secs(120)).expect("tick").expect("finished");
    assert_eq!(f.ops(), before + 2);
    assert_eq!(last_description(&f), "2 file(s) changed\n\na.txt\nb.txt");

    // And a mount over a spool with nothing in it finishes nothing.
    let idle = f.remount();
    assert!(idle.tick(t0).expect("tick").is_none());
    assert!(idle.tick(t0 + secs(500)).expect("tick").is_none());
    assert_eq!(f.ops(), before + 2);
}

#[test]
fn a_failed_tick_is_tried_again_a_quiet_period_later() {
    use std::sync::atomic::Ordering;
    let f = fixture();
    let t0 = Instant::now();
    put(&f.mount, "a.txt", b"a");
    f.mount.tick(t0).expect("tick");
    f.repo.fail_apply.store(true, Ordering::SeqCst);
    assert!(f.mount.tick(t0 + secs(120)).is_err());
    f.repo.fail_apply.store(false, Ordering::SeqCst);
    assert!(f.mount.tick(t0 + secs(121)).expect("tick").is_none());
    f.mount
        .tick(t0 + secs(240))
        .expect("tick")
        .expect("finished");
    assert_eq!(f.in_repo("a.txt").as_deref(), Some(&b"a"[..]));
}

#[test]
fn a_conflicted_path_is_an_empty_file_that_a_write_resolves() {
    let f = fixture();
    let bob_id = id("bob");
    let bob_dir = tempfile::TempDir::new().expect("temp dir");
    let bob = mount(&f.repo, &bob_id, bob_dir.path());

    // Both replace the same file. Alice lands first, then Bob is rebased.
    put(&f.mount, "plan.txt", b"alice's plan");
    put(&bob, "plan.txt", b"bob's plan");
    f.mount.flush().expect("flush");
    bob.flush().expect("flush");
    f.repo.finish(&f.id, "alice").expect("finish");
    f.repo.finish(&bob_id, "bob").expect("finish");
    let trunk = f.repo.trunk().expect("trunk");
    assert!(matches!(
        f.repo.land(&f.id, &trunk).expect("land"),
        LandOutcome::Landed { .. }
    ));
    let rebased = f.repo.rebase(&bob_id).expect("rebase");
    assert_eq!(rebased.conflicts.len(), 1);

    let attrs = bob.stat(&path("plan.txt")).expect("stat");
    assert_eq!((attrs.kind, attrs.size), (Kind::File, 0));
    assert_eq!(names(&bob, ""), ["plan.txt"]);
    assert!(matches!(
        bob.open_file(&path("plan.txt"), READ),
        Err(Error::Conflicted(_))
    ));

    put(&bob, "plan.txt", b"our plan");
    assert_eq!(get(&bob, "plan.txt"), b"our plan");
    bob.flush().expect("flush");
    let entry = f.repo.entry(&bob_id, &path("plan.txt")).expect("entry");
    assert!(matches!(entry.kind, EntryKind::File { size: 8, .. }));
    let resolved = f.repo.open_workspace(&bob_id).expect("workspace");
    assert!(resolved.conflicts.is_empty());
    assert_eq!(get(&bob, "plan.txt"), b"our plan");
}

#[test]
fn a_save_during_the_flush_puts_the_finish_off() {
    let f = fixture();
    let t0 = Instant::now();
    put(&f.mount, "a.txt", b"one");
    f.mount.tick(t0).expect("tick");
    let before = f.ops();
    let again = std::sync::Arc::clone(&f.mount);
    *f.repo.after_apply.lock().expect("step lock") =
        Some(Box::new(move || put(&again, "a.txt", b"two")));

    // The repository may hold half of that save, so it is not sealed yet.
    assert!(f.mount.tick(t0 + secs(120)).expect("tick").is_none());
    assert_eq!(f.ops(), before + 1, "the flush ran, the finish did not");
    assert!(f.mount.tick(t0 + secs(239)).expect("tick").is_none());
    f.mount
        .tick(t0 + secs(240))
        .expect("tick")
        .expect("finished");
    assert_eq!(f.in_repo("a.txt").as_deref(), Some(&b"two"[..]));
    assert_eq!(last_description(&f), "1 file(s) changed\n\na.txt");
}

#[test]
fn a_removal_the_repository_already_made_does_not_fail_the_flush() {
    let f = fixture();
    put(&f.mount, "a.txt", b"a");
    f.mount.flush().expect("flush");
    f.repo.finish(&f.id, "add").expect("finish");
    let trunk = f.repo.trunk().expect("trunk");
    f.repo.land(&f.id, &trunk).expect("land");

    // Bob hides the file. Before he flushes, Alice removes it and lands that.
    let bob_id = id("bob");
    let bob_dir = tempfile::TempDir::new().expect("temp dir");
    let bob = mount(&f.repo, &bob_id, bob_dir.path());
    bob.remove(&path("a.txt")).expect("remove");
    f.mount.remove(&path("a.txt")).expect("remove");
    f.mount.flush().expect("flush");
    f.repo.finish(&f.id, "remove").expect("finish");
    let trunk = f.repo.trunk().expect("trunk");
    f.repo.land(&f.id, &trunk).expect("land");
    f.repo.rebase(&bob_id).expect("rebase");

    put(&bob, "b.txt", b"b");
    bob.flush()
        .expect("a marker for a path that is gone is dropped");
    assert!(!bob_dir.path().join("gone/a.txt").exists());
    assert_eq!(names(&bob, ""), ["b.txt"]);
}

/// An editor asks for a file's time to notice that its buffer is out of date.
/// What somebody else landed used to show the time the mount was opened.
#[test]
fn a_file_that_a_landing_rewrote_has_a_new_time() {
    let f = fixture();
    let t0 = Instant::now();
    for p in ["plan.md", "mine.md", "same.md", "gone.md"] {
        put(&f.mount, p, b"zero");
    }
    f.mount.tick(t0).expect("tick");
    f.mount
        .tick(t0 + secs(120))
        .expect("tick")
        .expect("finished");
    let land = |login: &str| {
        f.repo.rebase(&id(login)).expect("rebase");
        let trunk = f.repo.trunk().expect("trunk");
        let landed = f.repo.land(&id(login), &trunk).expect("land");
        assert!(matches!(landed, LandOutcome::Landed { .. }), "{landed:?}");
    };
    let time = |p: &str| f.mount.stat(&path(p)).map(|attrs| attrs.mtime);
    land("alice");
    f.mount.tick(t0 + secs(121)).expect("tick");
    let before = ["plan.md", "mine.md", "same.md"].map(|p| time(p).expect("stat"));

    // Bob changes one file, removes one and adds one. Alice has one of her own
    // on the way, which the same rebase carries.
    let spool = tempfile::tempdir().expect("a directory");
    f.repo.open_workspace(&id("bob")).expect("bob");
    let bob = mount(&f.repo, &id("bob"), &spool.path().join("bob"));
    put(&bob, "plan.md", b"bob's");
    put(&bob, "new.md", b"bob's");
    bob.remove(&path("gone.md")).expect("remove");
    bob.tick(t0 + secs(200)).expect("tick");
    bob.tick(t0 + secs(320)).expect("tick").expect("finished");
    land("bob");
    put(&f.mount, "mine.md", b"one");
    let mine = time("mine.md").expect("stat");
    f.mount.flush().expect("flush");
    f.repo.rebase(&id("alice")).expect("rebase");
    f.mount.tick(t0 + secs(321)).expect("tick");

    assert_eq!(get(&f.mount, "plan.md"), b"bob's");
    assert!(time("plan.md").expect("stat") > before[0]);
    assert!(time("new.md").expect("stat") > before[0]);
    assert!(time("gone.md").is_err());
    assert_eq!(time("mine.md").expect("stat"), mine, "her own save");
    assert_eq!(time("same.md").expect("stat"), before[2], "nobody's");
    // And it stays at that, tick after tick.
    let after = time("plan.md").expect("stat");
    f.mount.tick(t0 + secs(322)).expect("tick");
    assert_eq!(time("plan.md").expect("stat"), after);
}
