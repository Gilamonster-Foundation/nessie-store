//! The mounted drive against the daemon. The tests make the calls that the
//! system makes when a program uses the folder.

use crate::copy::{NOW, Net, files, read, write};
use nessie_nefs::{Drive, Error, Served, Status, pin, serve};
use nessie_nfsserve::nfs::{fattr3, fileid3, ftype3, nfsstat3, sattr3};
use nessie_nfsserve::vfs::NFSFileSystem;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MB: usize = 1_000_000;

/// A drive that is mounted, as far as the drive can tell.
struct Mounted<'a> {
    net: &'a Net,
    folder: PathBuf,
    drive: Arc<Drive>,
    served: Served,
    clock: Instant,
}

type Found = Result<(fileid3, fattr3), nfsstat3>;

impl<'a> Mounted<'a> {
    fn new(net: &'a Net, login: &str, budget: usize) -> Self {
        let folder = net.at(&format!("{login}-drive"));
        let made = Drive::create(net.remote(login, "drive"), &folder, budget as u64);
        made.expect("create").sync().expect("the first pass");
        Self::open(net, folder)
    }

    fn open(net: &'a Net, folder: PathBuf) -> Self {
        let drive = Arc::new(Drive::open(&folder).expect("open"));
        let served = net.rt.block_on(serve(drive.clone())).expect("serve");
        Self {
            net,
            folder,
            drive,
            served,
            clock: Instant::now(),
        }
    }

    /// Stop, and start again from what the disk has.
    fn again(self) -> Self {
        let (net, folder) = (self.net, self.folder);
        net.rt.block_on(self.served.stop());
        drop(self.drive);
        Self::open(net, folder)
    }

    /// Time passes until what was saved is taken in.
    fn saved(&mut self) {
        self.served.settle(Duration::ZERO).expect("settle");
        for _ in 0..2 {
            self.drive.tick(self.clock).expect("tick");
            self.clock += Duration::from_secs(3);
        }
    }

    fn sync(&mut self) {
        self.saved();
        self.drive.sync().expect("sync");
        self.drive.tick(self.clock).expect("tick");
    }

    fn find(&self, path: &str) -> Found {
        let fs = self.served.files();
        self.net.rt.block_on(async {
            let mut id = fs.root_dir();
            for name in path.split('/').filter(|name| !name.is_empty()) {
                id = fs.lookup(id, &name.as_bytes().into()).await?;
            }
            Ok((id, fs.getattr(id).await?))
        })
    }

    fn parent(&self, path: &str) -> (fileid3, String) {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        (self.find(dir).expect("the directory").0, name.to_owned())
    }

    fn read(&self, path: &str) -> Result<Vec<u8>, nfsstat3> {
        let (id, attrs) = self.find(path)?;
        let fs = self.served.files();
        self.net.rt.block_on(async {
            let mut data = Vec::new();
            loop {
                let (some, end) = fs.read(id, data.len() as u64, 1 << 20).await?;
                data.extend(some);
                if end {
                    assert_eq!(data.len() as u64, attrs.size, "{path}");
                    return Ok(data);
                }
            }
        })
    }

    fn write(&self, path: &str, data: &[u8]) {
        let (dir, name) = self.parent(path);
        let fs = self.served.files();
        self.net.rt.block_on(async {
            let empty = sattr3 {
                size: nessie_nfsserve::nfs::set_size3::size(0),
                ..sattr3::default()
            };
            let name = name.as_bytes().into();
            let (id, _) = fs.create(dir, &name, empty).await.expect("create");
            for (at, some) in data.chunks(1 << 20).enumerate() {
                let at = (at as u64) << 20;
                fs.write(id, at, some).await.expect("write");
            }
            fs.commit(id, 0, 0).await.expect("commit");
        });
    }

    fn mkdir(&self, path: &str) {
        let (dir, name) = self.parent(path);
        let made = self.served.files();
        let made = self
            .net
            .rt
            .block_on(made.mkdir(dir, &name.as_bytes().into()));
        made.expect("mkdir");
    }

    fn remove(&self, path: &str) -> Result<(), nfsstat3> {
        let (dir, name) = self.parent(path);
        let fs = self.served.files();
        self.net
            .rt
            .block_on(fs.remove(dir, &name.as_bytes().into()))
    }

    fn rename(&self, from: &str, to: &str) {
        let ((from_dir, from), (to_dir, to)) = (self.parent(from), self.parent(to));
        let fs = self.served.files();
        let (from, to) = (from.as_bytes().into(), to.as_bytes().into());
        let moved = self
            .net
            .rt
            .block_on(fs.rename(from_dir, &from, to_dir, &to));
        moved.expect("rename");
    }

    fn list(&self, path: &str) -> Vec<(String, fattr3)> {
        let id = self.find(path).expect("the directory").0;
        let fs = self.served.files();
        self.net.rt.block_on(async {
            let (mut rows, mut after) = (Vec::new(), 0);
            loop {
                let some = fs.readdir(id, after, 3).await.expect("a listing");
                for entry in some.entries {
                    after = entry.cookie;
                    let name = String::from_utf8(entry.name.to_vec()).expect("UTF-8");
                    rows.push((name, entry.attr));
                }
                if some.end {
                    return rows;
                }
            }
        })
    }

    /// Everything in the volume, as [`files`] gives it for a folder.
    fn files(&self) -> BTreeMap<String, (char, Vec<u8>)> {
        let (mut files, mut todo) = (BTreeMap::new(), vec![String::new()]);
        while let Some(dir) = todo.pop() {
            for (name, attrs) in self.list(&dir) {
                let path = format!("{dir}/{name}").trim_start_matches('/').to_owned();
                let fs = self.served.files();
                match attrs.ftype {
                    ftype3::NF3DIR => todo.push(path),
                    ftype3::NF3LNK => {
                        let target = self.net.rt.block_on(fs.readlink(attrs.fileid));
                        files.insert(path, ('l', target.expect("a link").to_vec()));
                    }
                    _ => {
                        let kind = if attrs.mode & 0o100 == 0 { 'f' } else { 'x' };
                        let data = self.read(&path).expect("read");
                        files.insert(path, (kind, data));
                    }
                }
            }
        }
        files
    }

    fn status(&self) -> Status {
        Status::of(&self.folder).expect("a status")
    }

    fn kept(&self) -> usize {
        usize::try_from(self.status().kept.expect("a drive").bytes).expect("small")
    }
}

fn noise(len: usize, seed: u8) -> Vec<u8> {
    let step = |x: u32| x.wrapping_mul(1_103_515_245).wrapping_add(12345);
    let numbers = std::iter::successors(Some(u32::from(seed)), |x| Some(step(*x)));
    numbers.map(|x| x.to_be_bytes()[0]).take(len).collect()
}

/// Every name is there at once. A content comes when it is read, and can then be
/// read without a network. One that is not here is an error at once.
#[test]
fn a_drive_shows_everything_and_fetches_what_is_read() {
    let net = Net::new();
    let (mut bob, b) = net.clone("bob", "laptop");
    write(&b, "docs/plan.md", "the plan");
    write(&b, "docs/deep/er/note", "a note");
    write(&b, "big", noise(3 * MB, 1));
    write(&b, "other", noise(3 * MB, 2));
    write(&b, "run.sh", "#!/bin/sh");
    let exec = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(b.join("run.sh"), exec).expect("chmod");
    std::os::unix::fs::symlink("docs/plan.md", b.join("link")).expect("symlink");
    bob.sync(NOW).expect("sync");

    let mut drive = Mounted::new(&net, "alice", 100 * MB);
    let names: Vec<_> = drive.list("").into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["big", "docs", "link", "other", "run.sh"]);
    assert_eq!(drive.find("big").expect("big").1.size, 3 * MB as u64);
    assert!(drive.kept() < MB, "no content is here yet");
    assert_eq!(drive.read("big").expect("read"), noise(3 * MB, 1));
    assert!((3 * MB..4 * MB).contains(&drive.kept()));
    assert_eq!(drive.read("docs/plan.md").expect("read"), b"the plan");

    net.set("down", true);
    drive.served.settle(Duration::ZERO).expect("settle");
    drive.drive.sync().expect_err("down");
    assert_eq!(drive.read("big").expect("read"), noise(3 * MB, 1));
    let asked = Instant::now();
    assert!(matches!(drive.read("other"), Err(nfsstat3::NFS3ERR_IO)));
    assert!(asked.elapsed() < Duration::from_secs(2), "nobody waited");
    // What replaces all of a file does not need what was in it.
    drive.write("other", b"all new");
    assert_eq!(drive.read("other").expect("read"), b"all new");
    net.set("down", false);
    drive.sync();
    bob.sync(NOW).expect("sync");
    assert_eq!(drive.files(), files(&b));
    assert!(drive.find("nothing").is_err() && drive.find("big/below").is_err());
}

/// What is saved without a network stays over a restart, lands, and comes back.
#[test]
fn work_on_a_drive_is_kept_and_lands() {
    let net = Net::new();
    let (mut bob, b) = net.clone("bob", "laptop");
    write(&b, "plan.md", "zero");
    write(&b, "docs/a", "a");
    write(&b, "docs/b", "b");
    bob.sync(NOW).expect("sync");
    let mut drive = Mounted::new(&net, "alice", 100 * MB);
    assert_eq!(drive.read("plan.md").expect("read"), b"zero");

    net.set("down", true);
    drive.write("plan.md", b"one");
    drive.write("new.bin", &noise(2 * MB, 3));
    drive.mkdir("made");
    drive.write("made/x", b"x");
    drive.rename("docs", "papers");
    drive.remove("papers/b").expect("remove");
    assert!(matches!(
        drive.remove("made"),
        Err(nfsstat3::NFS3ERR_NOTEMPTY)
    ));
    drive.saved();
    assert!(matches!(drive.drive.sync(), Err(Error::Unreachable(_))));
    assert!(drive.status().waiting > 0);
    drive.write("late.md", b"not taken in yet");
    drive.write(".DS_Store", b"never sent");
    assert_eq!(drive.status().changed, ["late.md"]);
    drive.remove(".DS_Store").expect("remove");
    let mut drive = drive.again();
    assert_eq!(drive.read("plan.md").expect("read"), b"one");
    assert_eq!(drive.read("late.md").expect("read"), b"not taken in yet");
    net.set("down", false);
    drive.sync();
    assert_eq!(drive.status().waiting, 0);

    bob.sync(NOW).expect("sync");
    assert_eq!(files(&b), drive.files());
    let names = ["late.md", "made/x", "new.bin", "papers/a", "plan.md"];
    assert!(files(&b).keys().eq(names));
    // And the other way, into a file that was read before.
    write(&b, "plan.md", "from bob, and longer");
    bob.sync(NOW).expect("sync");
    drive.sync();
    assert_eq!(
        drive.read("plan.md").expect("read"),
        b"from bob, and longer"
    );
}

/// Somebody else's version does not slip under a file that is being written.
#[test]
fn a_file_changed_on_both_sides_leaves_both_versions() {
    let net = Net::new();
    let (mut bob, b) = net.clone("bob", "laptop");
    write(&b, "plan.md", "zero");
    write(&b, "quiet.md", "zero");
    bob.sync(NOW).expect("sync");
    let mut drive = Mounted::new(&net, "alice", 100 * MB);
    drive.write("plan.md", b"alice's");
    for name in ["plan.md", "quiet.md"] {
        write(&b, name, "bob's");
    }
    bob.sync(NOW).expect("sync");
    // Still open: the trunk has to wait.
    drive.drive.sync().expect("sync");
    assert_eq!(drive.read("quiet.md").expect("read"), b"zero");
    assert_eq!(drive.read("plan.md").expect("read"), b"alice's");
    drive.sync();
    bob.sync(NOW).expect("sync");
    assert_eq!(drive.files(), files(&b));
    assert_eq!(read(&b, "plan.md"), "bob's");
    let both = files(&b);
    let mut plans = both.iter().filter(|(name, _)| name.starts_with("plan"));
    assert!(plans.any(|(_, (_, text))| text == b"alice's"), "{both:?}");
}

/// Over its budget a drive drops what was not read for longest. What has not
/// landed stays, and so does what is pinned.
#[test]
fn a_drive_keeps_to_its_budget_and_drops_nothing_that_is_needed() {
    let net = Net::new();
    let (mut bob, b) = net.clone("bob", "laptop");
    for n in 1..=6 {
        write(&b, &format!("f{n}"), noise(2 * MB, n));
    }
    write(&b, "pinned/p", noise(2 * MB, 7));
    bob.sync(NOW).expect("sync");
    let mut drive = Mounted::new(&net, "alice", 7 * MB);
    pin(&drive.folder, "pinned", true).expect("pin");
    for n in 1..=6 {
        assert_eq!(
            drive.read(&format!("f{n}")).expect("read"),
            noise(2 * MB, n)
        );
        drive.sync();
        assert!(drive.kept() <= 7 * MB, "{}", drive.kept());
    }

    net.set("down", true);
    drive.write("mine", &noise(9 * MB, 9));
    drive.saved();
    drive.drive.sync().expect_err("down");
    drive.drive.sync().expect_err("still down");
    assert_eq!(drive.read("mine").expect("read"), noise(9 * MB, 9));
    assert_eq!(drive.read("pinned/p").expect("read"), noise(2 * MB, 7));
    assert!(drive.read("f1").is_err(), "it had to go");
    assert_eq!(drive.read("f6").expect("read"), noise(2 * MB, 6));
    net.set("down", false);
    drive.sync();
    drive.sync();
    assert!(drive.kept() <= 7 * MB, "{}", drive.kept());
    bob.sync(NOW).expect("sync");
    assert_eq!(files(&b)["mine"].1, noise(9 * MB, 9));
    assert_eq!(drive.read("f1").expect("fetched again"), noise(2 * MB, 1));
}

/// A power cut can leave half of a content that was fetched. It is fetched again.
#[test]
fn a_damaged_copy_is_fetched_again() {
    let net = Net::new();
    let (mut bob, b) = net.clone("bob", "laptop");
    write(&b, "f", noise(MB, 1));
    bob.sync(NOW).expect("sync");
    let drive = Mounted::new(&net, "alice", 100 * MB);
    assert_eq!(drive.read("f").expect("read"), noise(MB, 1));
    drive.served.settle(Duration::ZERO).expect("settle");
    let store = net.at(".alice-drive.nefs/store");
    let mut todo = vec![store];
    let mut damaged = 0;
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(dir).expect("the store") {
            let (path, md) = entry
                .and_then(|e| Ok((e.path(), e.metadata()?)))
                .expect("stat");
            if md.is_dir() {
                todo.push(path);
            } else if md.len() == MB as u64 {
                fs::write(path, noise(MB / 2, 1)).expect("damage");
                damaged += 1;
            }
        }
    }
    assert_eq!(damaged, 1);
    assert_eq!(drive.read("f").expect("read"), noise(MB, 1));
}

/// Regression: NFS has no close, and every file of a large copy stayed open
/// until the copy was over. macOS allows a program 256 open files.
#[cfg(target_os = "linux")]
#[test]
fn many_files_can_be_written_in_one_go() {
    let net = Net::new();
    let mut drive = Mounted::new(&net, "alice", 100 * MB);
    let text = |n| format!("file {n}").into_bytes();
    for n in 0..400 {
        drive.write(&format!("f{n}"), &text(n));
    }
    let spool = net.at(".alice-drive.nefs").join("spool");
    let open = fs::read_dir("/proc/self/fd").expect("the open files");
    let open = open.filter_map(|fd| fs::read_link(fd.ok()?.path()).ok());
    let open = open.filter(|file| file.starts_with(&spool)).count();
    assert!((1..=100).contains(&open), "{open}");
    for n in 0..400 {
        assert_eq!(drive.read(&format!("f{n}")).expect("read"), text(n));
    }
    drive.sync();
    let (_bob, b) = net.clone("bob", "laptop");
    let got = Vec::from_iter(files(&b).into_values().map(|(_, text)| text));
    assert!(got.len() == 400 && (0..400).all(|n| got.contains(&text(n))));
}

/// As the program runs it: passes on a thread of their own, next to a user who
/// goes on writing and somebody else who works on the same volume.
#[test]
fn work_goes_on_while_a_pass_runs() {
    let net = Net::new();
    let (mut bob, b) = net.clone("bob", "laptop");
    let mut drive = Mounted::new(&net, "alice", MB / 100);
    let done = AtomicBool::new(false);
    let last = |n: usize| format!("{n} ").repeat(n + 1);
    std::thread::scope(|threads| {
        let syncing = drive.drive.clone();
        threads.spawn(|| {
            let drive = syncing;
            while !done.load(Ordering::Relaxed) {
                drive.sync().expect("sync");
            }
        });
        threads.spawn(|| {
            for n in 0..12 {
                write(&b, &format!("bob{}", n % 5), last(n));
                bob.sync(NOW).expect("sync");
            }
        });
        for n in 0..150 {
            drive.write(&format!("f{}", n % 7), last(n).as_bytes());
            drive.write("gone", b"soon");
            drive.remove("gone").expect("remove");
            if n % 3 == 0 {
                drive.saved();
            }
        }
        done.store(true, Ordering::Relaxed);
    });
    for _ in 0..2 {
        drive.sync();
        bob.sync(NOW).expect("sync");
    }
    let all = drive.files();
    assert!(all.keys().eq(files(&b).keys()) && all == files(&b));
    assert_eq!(all.len(), 12, "{:?}", all.keys());
    for n in 143..150 {
        assert_eq!(all[&format!("f{}", n % 7)].1, last(n).as_bytes());
    }
}

/// A drive and a folder at work at random on the same few files, with outages
/// and restarts. The drive keeps next to nothing.
#[test]
fn a_drive_and_a_folder_come_to_the_same() {
    let net = Net::new();
    let (mut bob, b) = net.clone("bob", "laptop");
    let mut drive = Mounted::new(&net, "alice", MB / 100);
    for dir in ["d", "g"] {
        write(&b, &format!("{dir}/stays"), dir);
    }
    bob.sync(NOW).expect("sync");
    drive.sync();
    let mut seed = 0x2545_F491_4F6C_DD1D_u64;
    let mut next = |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % below
    };
    let names = ["a", "b", "d/a", "d/b", "g/h"];
    for step in 0..120 {
        let path = names[usize::try_from(next(5)).expect("small")];
        let text = format!("{step}\n").repeat(1 + step % 7);
        match (next(2) == 0, next(10)) {
            (true, 0..5) => drive.write(path, text.as_bytes()),
            (true, 5..7) => drop(drive.remove(path)),
            (true, 7) => {
                net.set("down", true);
                drive.saved();
                drive.drive.sync().expect_err("down");
                net.set("down", false);
            }
            (true, 8) => drive = drive.again(),
            (true, _) => drive.sync(),
            (false, 0..5) => write(&b, path, text),
            (false, 5..7) => drop(fs::remove_file(b.join(path))),
            (false, _) => drop(bob.sync(NOW).expect("sync")),
        }
    }
    for _ in 0..2 {
        drive.sync();
        bob.sync(NOW).expect("sync");
    }
    assert_eq!(drive.files(), files(&b));
}
