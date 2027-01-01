//! The client with its own copy against the daemon: the real merge loop, a
//! git-backed volume, and the stock `ssh`.

use super::{git, serve_keys, start};
use nessie_nefs::{Copy, Error, Remote, Report, Status};
use nessie_store::nefs::Started;
use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, PrivateKey};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;

pub const NOW: Duration = Duration::ZERO;

/// The network, as the client's `ssh` program: gone while `down` exists, and
/// cut in the middle of an upload while `cut` does.
const SSH: &str = r#"
cd "$(dirname "$0")"
login=$1; shift
if [ -e down ]; then echo "no route to host" >&2; exit 255; fi
connect() {
    ssh -F /dev/null -p "$(cat port)" -i "$login.key" -l "$login" \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
        -o IdentitiesOnly=yes -o IdentityAgent=none "$@"
}
case "$*" in
    *"nefs/1 put "*)
        echo put >> log
        if [ -e cut ]; then head -c 1500000 | connect "$@"; exit 255; fi
        tee last-put | connect "$@" ;;
    *) connect "$@" ;;
esac
"#;

/// The daemon with the volume `notes`, and a network to it.
pub struct Net {
    dir: TempDir,
    config: String,
    started: Option<Started>,
    // Last, so that everything above is gone before its threads are.
    pub rt: Runtime,
}

impl Net {
    pub fn new() -> Self {
        let rt = Runtime::new().expect("a runtime");
        let dir = tempfile::tempdir().expect("a directory");
        let mut published = BTreeMap::new();
        for login in ["alice", "bob", "carol"] {
            let key = PrivateKey::random(&mut rand010::rng(), Algorithm::Ed25519).expect("a key");
            key.write_openssh_file(dir.path().join(format!("{login}.key")), LineEnding::LF)
                .expect("the key file");
            let public = key.public_key().to_openssh().expect("a line");
            published.insert(login.to_owned(), public);
        }
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).expect("bind");
        let keys_url = format!("http://{}", listener.local_addr().expect("an address"));
        rt.spawn(serve_keys(listener, published));
        fs::write(dir.path().join("ssh.sh"), SSH).expect("write");
        let config = format!(
            r#"
data_dir = "{}/data"
[sshd]
listen = "127.0.0.1:0"
allow = ["alice", "bob", "carol"]
quiet_secs = 0
keys_url = "{keys_url}"
[[volume]]
name = "notes"
trunk = "main"
land = "trunk"
[volume.access]
alice = "admin"
bob = "write"
carol = "read"
"#,
            dir.path().display()
        );
        let mut net = Self {
            dir,
            config,
            started: None,
            rt,
        };
        net.start();
        net
    }

    fn start(&mut self) {
        let started = self.rt.block_on(start(&self.config));
        fs::write(self.at("port"), started.addr.port().to_string()).expect("write");
        self.started = Some(started);
    }

    fn stop(&mut self) {
        let started = self.started.take().expect("it runs");
        self.rt.block_on(started.stop()).expect("a clean stop");
    }

    pub fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn set(&self, name: &str, on: bool) {
        if on {
            fs::write(self.at(name), "").expect("write");
        } else {
            fs::remove_file(self.at(name)).expect("remove");
        }
    }

    /// A new copy for `login`, named `copy`, with everything in it.
    pub fn clone(&self, login: &str, copy: &str) -> (Copy, PathBuf) {
        let folder = self.at(&format!("{login}-{copy}"));
        let mut made = Copy::create(self.remote(login, copy), &folder).expect("create");
        made.sync(NOW).expect("the first pass");
        (made, folder)
    }

    pub fn remote(&self, login: &str, copy: &str) -> Remote {
        let script = self.at("ssh.sh").to_str().expect("UTF-8").to_owned();
        Remote {
            ssh: vec!["sh".to_owned(), script, login.to_owned()],
            host: "127.0.0.1".to_owned(),
            volume: "notes".to_owned(),
            copy: copy.to_owned(),
        }
    }

    fn git(&self, args: &[&str]) -> String {
        git(&self.at("data/volumes/notes/git"), args)
    }
}

/// Every file of a folder, with what makes it what it is.
pub fn files(top: &Path) -> BTreeMap<String, (char, Vec<u8>)> {
    let mut files = BTreeMap::new();
    let mut todo = vec![top.to_owned()];
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(dir).expect("a directory") {
            let path = entry.expect("an entry").path();
            let meta = fs::symlink_metadata(&path).expect("metadata");
            let name = path.strip_prefix(top).expect("inside").to_str();
            let name = name.expect("UTF-8").to_owned();
            if name == ".nefs-local" {
                continue;
            }
            if meta.is_dir() {
                todo.push(path);
            } else if meta.is_symlink() {
                let target = fs::read_link(&path).expect("a link").into_os_string();
                files.insert(name, ('l', target.into_encoded_bytes()));
            } else {
                let kind = if meta.mode() & 0o100 == 0 { 'f' } else { 'x' };
                files.insert(name, (kind, fs::read(&path).expect("read")));
            }
        }
    }
    files
}

pub fn write(top: &Path, path: &str, contents: impl AsRef<[u8]>) {
    let path = top.join(path);
    fs::create_dir_all(path.parent().expect("a parent")).expect("directories");
    fs::write(path, contents).expect("write");
}

pub fn read(top: &Path, path: &str) -> String {
    String::from_utf8(fs::read(top.join(path)).expect("read")).expect("UTF-8")
}

fn waiting(folder: &Path) -> usize {
    Status::of(folder).expect("a status").waiting
}

#[test]
fn what_one_copy_holds_the_other_gets() {
    let net = Net::new();
    let (mut alice, a) = net.clone("alice", "laptop");
    let (mut bob, b) = net.clone("bob", "laptop");
    assert!(files(&a).is_empty());

    let big: Vec<u8> = (0..3_000_000_u32).map(|i| (i % 251) as u8).collect();
    write(&a, "plan.md", "the plan");
    write(&a, "docs/deep/er/big.bin", &big);
    write(&a, "docs/twin.bin", &big);
    write(&a, "run.sh", "#!/bin/sh");
    fs::set_permissions(a.join("run.sh"), fs::Permissions::from_mode(0o755)).expect("chmod");
    symlink("plan.md", a.join("link")).expect("symlink");
    symlink("/nowhere/at all", a.join("docs/dangling")).expect("symlink");
    // None of these belongs in the volume.
    write(&a, ".gitignore", "target/\n*.tmp\n");
    write(&a, "target/debug/out", "built");
    write(&a, "docs/x.tmp", "scratch");
    write(&a, ".plan.md.swp", "debris");
    write(&a, "sub/.git/config", "another repository");

    let done = alice.sync(NOW).expect("sync");
    assert_eq!((done.captured, done.landed, done.waiting), (7, 1, 0));
    let got = bob.sync(NOW).expect("sync");
    assert_eq!(got.received, 7);
    let mut held = files(&a);
    for name in [
        "target/debug/out",
        "docs/x.tmp",
        ".plan.md.swp",
        "sub/.git/config",
    ] {
        held.remove(name).expect("still there");
    }
    assert_eq!(files(&b), held);
    assert_eq!(bob.sync(NOW).expect("sync"), Report::default());

    // What goes, moves and changes its kind.
    fs::remove_dir_all(b.join("docs/deep")).expect("remove");
    fs::remove_file(b.join("plan.md")).expect("remove");
    write(&b, "plan.md/now a directory", "1");
    fs::remove_file(b.join("docs/twin.bin")).expect("remove");
    fs::remove_file(b.join("docs/dangling")).expect("remove");
    fs::remove_dir(b.join("docs")).expect("remove");
    write(&b, "docs", "now a file");
    fs::set_permissions(b.join("run.sh"), fs::Permissions::from_mode(0o644)).expect("chmod");
    bob.sync(NOW).expect("sync");
    // `docs` still holds an ignored file of alice's, which must not go.
    alice.sync(NOW).expect("sync");
    assert_eq!(read(&a, "docs/x.tmp"), "scratch");
    let status = Status::of(&a).expect("a status");
    assert!(status.in_the_way.iter().eq(["docs"]), "{status:?}");
    fs::remove_file(a.join("docs/x.tmp")).expect("remove");
    fs::remove_dir(a.join("docs")).expect("remove");
    alice.sync(NOW).expect("sync");
    assert_eq!(read(&a, "docs"), "now a file");
    assert_eq!(read(&a, "plan.md/now a directory"), "1");
    for name in ["target/debug/out", ".plan.md.swp", "sub/.git/config"] {
        fs::remove_file(a.join(name)).expect("remove");
    }
    assert_eq!(files(&a), files(&b));
    assert!(Status::of(&a).expect("a status").in_the_way.is_empty());
    assert_eq!(
        net.git(&["log", "--format=%an", "main"]),
        "bob\nalice\nnessie-store"
    );
}

/// A week offline, and the same file changed elsewhere meanwhile.
#[test]
fn work_without_a_network_is_kept_and_lands_in_order() {
    let mut net = Net::new();
    let (mut alice, a) = net.clone("alice", "laptop");
    let (mut bob, b) = net.clone("bob", "laptop");
    write(&a, "plan.md", "zero\n");
    write(&a, "other.md", "other\n");
    alice.sync(NOW).expect("sync");
    bob.sync(NOW).expect("sync");

    net.set("down", true);
    for day in ["one", "two", "three"] {
        write(&a, "plan.md", format!("{day}\n"));
        write(&a, &format!("{day}.md"), day);
        assert!(matches!(alice.sync(NOW), Err(Error::Unreachable(_))));
    }
    fs::remove_file(a.join("one.md")).expect("remove");
    alice.sync(NOW).expect_err("still down");
    let status = Status::of(&a).expect("a status");
    assert_eq!(status.waiting, 4);
    assert!(status.changed.is_empty());
    assert!(
        status
            .trouble
            .expect("trouble")
            .contains("no route to host")
    );
    // The laptop restarts.
    drop(alice);
    let mut alice = Copy::open(&a.join("..").join("alice-laptop")).expect("open");
    net.set("down", false);

    write(&b, "plan.md", "bob's\n");
    write(&b, "bob.md", "b");
    bob.sync(NOW).expect("sync");
    // So does the server.
    net.stop();
    net.start();

    let done = alice.sync(NOW).expect("sync");
    assert_eq!(done.waiting, 0);
    bob.sync(NOW).expect("sync");
    assert_eq!(files(&a), files(&b));
    // Conformance case 5: both versions are files.
    let plans: Vec<_> = files(&a)
        .into_iter()
        .filter(|(n, _)| n.starts_with("plan"))
        .collect();
    let mut texts: Vec<_> = plans.iter().map(|(_, (_, text))| text.as_slice()).collect();
    texts.sort_unstable();
    assert_eq!(texts, [&b"bob's\n"[..], b"three\n"], "{plans:?}");
    assert_eq!(read(&a, "bob.md"), "b");
    assert!(!b.join("one.md").exists() && b.join("two.md").exists());

    // With nobody else at the same files, each change lands as its own commit.
    net.set("down", true);
    for day in ["four", "five", "six"] {
        write(&a, "two.md", day);
        alice.sync(NOW).expect_err("down");
    }
    net.set("down", false);
    write(&b, "bob.md", "more");
    bob.sync(NOW).expect("sync");
    assert_eq!(alice.sync(NOW).expect("sync").landed, 3);
    let log = net.git(&["log", "-3", "--format=%an", "main", "--", "two.md"]);
    assert_eq!(log, ["alice"; 3].join("\n"));
    assert_eq!(read(&a, "bob.md"), "more");
}

#[test]
fn an_upload_that_was_cut_goes_on_with_what_is_missing() {
    let net = Net::new();
    let (mut alice, a) = net.clone("alice", "laptop");
    let big: Vec<u8> = (0..900_000_u32).flat_map(u32::to_le_bytes).collect();
    for name in ["1", "2", "3", "4"] {
        write(
            &a,
            name,
            &big[name.parse::<usize>().expect("a number")..][..900_000],
        );
    }
    net.set("cut", true);
    eprintln!("{:?}", alice.sync(NOW).expect_err("cut"));
    assert_eq!(waiting(&a), 1);
    assert_eq!(net.git(&["rev-list", "--count", "main"]), "1");
    net.set("cut", false);
    alice.sync(NOW).expect("sync");
    let sent = fs::metadata(net.at("last-put")).expect("the upload").len();
    assert!(
        (2_700_000..2_800_000).contains(&sent),
        "{sent} bytes sent again"
    );
    assert_eq!(waiting(&a), 0);
    let (_bob, b) = net.clone("bob", "laptop");
    assert_eq!(files(&a), files(&b));
}

/// A pass that runs while the user is at work does not touch what they just
/// saved, and the trunk's version does not get lost under it either.
#[test]
fn a_file_saved_a_moment_ago_is_neither_sent_nor_replaced() {
    let hour = Duration::from_secs(3600);
    let net = Net::new();
    let (mut alice, a) = net.clone("alice", "laptop");
    let (mut bob, b) = net.clone("bob", "laptop");
    write(&a, "plan.md", "zero\n");
    write(&a, "quiet.md", "zero\n");
    alice.sync(NOW).expect("sync");
    bob.sync(NOW).expect("sync");
    for name in ["plan.md", "quiet.md", "new.md"] {
        write(&b, name, "bob's\n");
    }
    bob.sync(NOW).expect("sync");

    write(&a, "plan.md", "alice's\n");
    write(&a, "new.md", "alice's\n");
    let done = alice.sync(hour).expect("sync");
    assert_eq!((done.captured, done.received), (0, 1));
    assert_eq!(read(&a, "plan.md"), "alice's\n");
    assert_eq!(read(&a, "new.md"), "alice's\n");
    assert_eq!(read(&a, "quiet.md"), "bob's\n");
    alice.sync(NOW).expect("sync");
    bob.sync(NOW).expect("sync");
    assert_eq!(files(&a), files(&b));
    for stem in ["plan", "new"] {
        let here = files(&a);
        let texts = here.iter().filter(|(name, _)| name.starts_with(stem));
        assert_eq!(
            texts.count(),
            2,
            "both versions of {stem} in {:?}",
            here.keys()
        );
    }
}

/// A link of the user's does not lead a pass out of the folder, and neither
/// does one of the volume's.
#[test]
fn nothing_outside_the_folder_is_touched() {
    let net = Net::new();
    let (mut alice, a) = net.clone("alice", "laptop");
    let (mut bob, b) = net.clone("bob", "laptop");
    write(&a, "dir/file", "inside");
    alice.sync(NOW).expect("sync");
    bob.sync(NOW).expect("sync");
    let outside = net.at("outside");
    write(&outside, "file", "inside");
    write(&outside, "secret", "secret");

    // `dir/file` can still be read, through the link, and is not in the folder.
    fs::remove_dir_all(a.join("dir")).expect("remove");
    symlink(&outside, a.join("dir")).expect("symlink");
    fs::remove_file(b.join("dir/file")).expect("remove");
    write(&b, "dir/other", "more");
    bob.sync(NOW).expect("sync");
    alice.sync(NOW).expect("sync");
    bob.sync(NOW).expect("sync");
    alice.sync(NOW).expect("sync");
    assert_eq!(read(&outside, "file"), "inside");
    assert_eq!(fs::read_dir(&outside).expect("a directory").count(), 2);
    let trunk = net.git(&["ls-tree", "-r", "--name-only", "main"]);
    assert!(!trunk.contains("secret"), "{trunk}");
}

#[test]
fn a_copy_says_what_it_cannot_do() {
    let net = Net::new();
    // A reader may look. What they write stays with them.
    let (mut carol, c) = net.clone("carol", "laptop");
    write(&c, "mine.md", "mine");
    for _ in 0..2 {
        let refused = carol.sync(NOW);
        assert!(matches!(refused, Err(Error::Refused(_))), "{refused:?}");
    }
    assert_eq!(waiting(&c), 1);
    assert_eq!(read(&c, "mine.md"), "mine");

    assert!(matches!(Copy::open(&c), Err(Error::InUse(_))));
    let again = Copy::create(net.remote("carol", "laptop"), &c);
    assert!(matches!(again, Err(Error::Invalid(_))));
    assert!(matches!(Copy::open(net.dir.path()), Err(Error::Invalid(_))));
    for name in ["", "a b", "../x", "default"] {
        let made = Copy::create(net.remote("alice", name), &net.at("new"));
        // `default` is the workspace of the mounted volume. The server says so
        // when the first change is sent.
        assert_eq!(made.is_ok(), name == "default", "{name:?}");
    }
}

/// Two people at work at random, on the same few files, with a pass now and
/// then. In the end both have the same, and it is the trunk.
#[test]
fn two_copies_come_to_the_same() {
    let net = Net::new();
    let (mut alice, a) = net.clone("alice", "laptop");
    let (mut bob, b) = net.clone("bob", "laptop");
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % below
    };
    let names = ["a", "d/a", "d/b", "d/e/c", "f.md", "g/h"];
    for step in 0..120 {
        let (copy, top) = if next(2) == 0 {
            (&mut alice, &a)
        } else {
            (&mut bob, &b)
        };
        let path = top.join(names[usize::try_from(next(6)).expect("small")]);
        match next(10) {
            0..5 if !path.is_dir() => {
                let parent = path.parent().expect("a parent");
                // A file may be where the directory would go.
                if fs::create_dir_all(parent).is_ok() {
                    fs::write(&path, format!("{step}\n")).expect("write");
                }
            }
            5..7 => drop(fs::remove_file(&path)),
            _ => drop(copy.sync(NOW).expect("sync")),
        }
    }
    for _ in 0..2 {
        alice.sync(NOW).expect("sync");
        bob.sync(NOW).expect("sync");
    }
    assert_eq!(files(&a), files(&b));
    let trunk = net.git(&["ls-tree", "-r", "--name-only", "-z", "main"]);
    let trunk: Vec<&str> = trunk.split_terminator('\0').collect();
    let mut trunk: Vec<String> = trunk.iter().map(|name| (*name).to_owned()).collect();
    trunk.sort();
    assert!(trunk.iter().eq(files(&a).keys()));
}

/// Two names that differ in case, or in how an accent is written, are two files
/// of a volume and one on most Macs. Neither may take the other's place there.
#[test]
fn names_that_a_disk_cannot_tell_apart_stay_two_files() {
    let net = Net::new();
    let (mut alice, a) = net.clone("alice", "laptop");
    let (mut bob, b) = net.clone("bob", "laptop");
    write(&a, "Read.md", "alice's");
    write(&a, "caf\u{e9}", "alice's");
    write(&b, "read.md", "bob's");
    write(&b, "cafe\u{301}", "bob's");
    let trunk = || {
        let names = net.git(&["ls-tree", "-r", "--name-only", "-z", "main"]);
        names.split_terminator('\0').count()
    };
    for _ in 0..2 {
        alice.sync(NOW).expect("sync");
        bob.sync(NOW).expect("sync");
    }
    assert_eq!(trunk(), 4);
    for (top, whose) in [(&a, "alice's"), (&b, "bob's")] {
        let held = files(top);
        let absent = Status::of(top).expect("a status").in_the_way;
        assert_eq!(held.len() + absent.len(), 4, "{held:?} {absent:?}");
        let own = held.values().filter(|(_, text)| text == whose.as_bytes());
        assert_eq!(own.count(), 2);
    }

    // Work goes on beside it, and the other file is not taken for gone.
    write(&a, "Read.md", "alice's, again");
    alice.sync(NOW).expect("sync");
    bob.sync(NOW).expect("sync");
    assert_eq!(trunk(), 4);
    assert_eq!(net.git(&["show", "main:Read.md"]), "alice's, again");
    assert_eq!(net.git(&["show", "main:read.md"]), "bob's");
    // With one of them gone, there is room for the other.
    fs::remove_file(a.join("Read.md")).expect("remove");
    alice.sync(NOW).expect("sync");
    alice.sync(NOW).expect("sync");
    assert_eq!(trunk(), 3);
    assert_eq!(read(&a, "read.md"), "bob's");
}

/// Regression: a status swept the unfinished files of the store, and the pass of
/// another program that was writing them failed.
#[test]
fn a_status_leaves_a_running_pass_alone() {
    let net = Net::new();
    let (_running, a) = net.clone("alice", "laptop");
    let unfinished = a.join(".nefs-local/store/tmp/1-1");
    write(&a, ".nefs-local/store/tmp/1-1", "half");
    Status::of(&a).expect("a status");
    assert!(unfinished.exists());
}

/// Regression: a child process has every lock of its parent until it runs its
/// own program, so a copy that was just closed could seem to be in use.
#[test]
fn a_copy_opens_again_while_other_programs_start() {
    let net = Net::new();
    let (copy, a) = net.clone("alice", "laptop");
    drop(copy);
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|threads| {
        for _ in 0..8 {
            threads.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let ran = std::process::Command::new("true").status();
                    assert!(ran.expect("a program").success());
                }
            });
        }
        let opened = (0..300).map(|_| Copy::open(&a).map(drop));
        let failed: Vec<_> = opened.filter_map(Result::err).collect();
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(failed.is_empty(), "{} times: {:?}", failed.len(), failed[0]);
    });
}
