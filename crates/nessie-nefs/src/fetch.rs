//! Bringing the folder up to a trunk commit.

use crate::files::Found;
use crate::state::is_local;
use crate::{Copy, Error};
use content_addressable::store::NodeStoreExt as _;
use content_addressable::structures::dir_tree::{DirNode, Link};
use nessie_backend_core::{CasBackend as _, DigestAlgo, DigestHasher, ReclaimableCas as _};
use nessie_repo::RepoPath;
use nessie_tree::wire::{Id, Root, hash};
use nessie_tree::{Nodes, apply, diff, digest};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufWriter, ErrorKind, Read, Write};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, mpsc};

/// How many threads wait for the disk to confirm a file.
const SYNCERS: usize = 16;

impl Copy {
    /// Bring the folder up to `target`, and make it the base of later changes.
    /// Every change made from the old base must have landed. Returns how many
    /// files that changed.
    ///
    /// Everything is fetched before the first file is touched, so this needs the
    /// network only for what is not here yet.
    pub(crate) fn bring_up_to(&mut self, target: Root) -> Result<usize, Error> {
        // A fetch that was begun is always ended, even if it changes nothing. One
        // that still looks open would later be taken up again, over whatever the
        // user has saved since.
        let disk = {
            let state = self.journal.state();
            if state.fetching.is_none() && target == state.base && state.disk == target.root {
                return Ok(0);
            }
            state.disk
        };
        self.journal.fetch_nodes(&target.root)?;
        let mut changes = diff(&Nodes(&self.journal.store), &disk, &target.root)?;
        self.fetch_contents(&changes)?;
        self.journal
            .edit(|state| state.fetching = Some(target.clone()))?;

        let known = self.known()?;
        let mut uses: HashMap<Id, usize> = HashMap::new();
        for (_, link) in &changes {
            if let Some(Link::File { id, .. }) = link {
                *uses.entry((*id).into()).or_default() += 1;
            }
        }
        self.multiply(&uses)?;
        // First what goes: a file may come where a directory was.
        changes.sort_by_key(|(_, link)| link.is_some());
        self.files.forget_names();
        let mut in_the_way = BTreeSet::new();
        let mut done = Vec::with_capacity(changes.len());
        let mut newer = false;
        for (path, link) in changes {
            let known = known.get(path.as_str());
            let mut left = 0;
            if let Some(Link::File { id, .. }) = &link {
                let uses = uses.get_mut(&Id::from(*id)).expect("counted above");
                *uses -= 1;
                left = *uses;
            }
            // What is done stays done after an error. The next pass finds it so.
            let placed = self
                .put_in_place(&path, known, link.as_ref(), left)
                .map_err(|e| io::Error::new(e.kind(), format!("{path}: {e}")))?;
            if placed {
                done.push((path, link));
            } else {
                newer |=
                    !is_local(path.as_str()) && (known.is_some() || self.files.has_file(&path));
                in_the_way.insert(path.as_str().to_owned());
            }
        }
        let disk = apply(&mut Nodes(&self.journal.store), Some(&disk), &done)?;
        // With something newer of the user's in the way, the base stays. It is
        // then sent as a change made from there, and does not replace what its
        // author never saw. What is in the way for good, such as a name that
        // the disk cannot tell from another, is only reported.
        self.journal.edit(|state| {
            state.disk = disk;
            state.fetching = None;
            state.in_the_way = in_the_way;
            if !newer {
                state.base = target;
                state.changes.clear();
            }
        })?;
        self.tidy()?;
        Ok(done.len())
    }

    /// Where a fetched content waits, or the `nth` copy of it.
    fn incoming(&self, id: &Id, nth: usize) -> PathBuf {
        let name = digest(hash(id).expect("the id of a content")).to_string();
        let name = format!("{}-{nth}", name.replace(':', "-"));
        self.journal.local("incoming").join(name)
    }

    /// Fetch the contents that `changes` need and that are not here.
    fn fetch_contents(&mut self, changes: &[(RepoPath, Option<Link>)]) -> Result<(), Error> {
        let mut wanted = BTreeMap::new();
        let known = self.known()?;
        for (path, link) in changes {
            let Some(Link::File { id, .. }) = link else {
                continue;
            };
            // Where something else is now, nothing will be put.
            let here = match self.files.look(path) {
                Ok(Found::Here(now, _)) => Some(now),
                _ => None,
            };
            if here.as_ref() == known.get(path.as_str())
                && !self.journal.store.has(&digest(id.digest_bytes()))?
                && !self.incoming(&(*id).into(), 0).exists()
            {
                wanted.insert(id.to_bytes(), Id::from(*id));
            }
        }
        let wanted: Vec<Id> = wanted.into_values().collect();
        // A file is called complete only once the disk has all of it. After a
        // power cut a short one would look like a change of the user's.
        let finish = |(file, part, whole): (File, PathBuf, PathBuf)| {
            file.sync_all()?;
            fs::rename(part, whole)
        };
        in_parallel(finish, |written| {
            self.journal.remote.get(&wanted, |id, _, bytes| {
                let whole = self.incoming(id, 0);
                let part = whole.with_extension("part");
                let mut to = Hashed {
                    to: BufWriter::new(File::create(&part)?),
                    hasher: DigestHasher::new(DigestAlgo::Blake3),
                };
                io::copy(bytes, &mut to)?;
                to.to.flush()?;
                if to.hasher.finalize() != digest(hash(id).expect("the id of a content")) {
                    return Err(Error::Answer(format!("something else was sent as {id}")));
                }
                let file = to.to.into_inner().map_err(|e| e.into_error())?;
                written((file, part, whole));
                Ok(())
            })
        })
    }

    /// Make the copies of contents that go to more than one path.
    fn multiply(&self, uses: &HashMap<Id, usize>) -> Result<(), Error> {
        let copy = |(from, to): (PathBuf, PathBuf)| {
            let part = to.with_extension("part");
            fs::copy(from, &part)?;
            File::open(&part)?.sync_all()?;
            fs::rename(part, to)
        };
        in_parallel(copy, |add| {
            for (id, uses) in uses {
                let from = self.incoming(id, 0);
                if *uses > 1 && from.exists() {
                    for nth in 1..*uses {
                        add((from.clone(), self.incoming(id, nth)));
                    }
                }
            }
            Ok(())
        })
    }

    /// Make `path` what the trunk has there. If something is there that the last
    /// pass did not leave, nothing is done and this returns `false`. `left` is how
    /// many paths still come that need the same content.
    // ponytail: a save in the instant between the look and the rename is lost.
    // `renameat2` with an exchange would close that, on Linux only.
    fn put_in_place(
        &mut self,
        path: &RepoPath,
        known: Option<&Link>,
        wanted: Option<&Link>,
        left: usize,
    ) -> io::Result<bool> {
        if is_local(path.as_str()) {
            return Ok(false);
        }
        // Before anything else: a link above must not lead out of the folder.
        if !self.parents(path, wanted.is_some())? {
            return Ok(wanted.is_none());
        }
        let now = match self.files.look(path) {
            Ok(Found::Nothing) => None,
            Ok(Found::Here(link, _)) => Some(link),
            Ok(Found::Other) => return Ok(wanted.is_none()),
            // It cannot be read, so it cannot be known to be replaceable.
            Err(_) => return Ok(false),
        };
        // On a disk that ignores case this may be another file of the volume.
        if now.is_some() && !self.files.is_exactly(path) {
            self.files.forget_names();
            if !self.files.is_exactly(path) {
                return Ok(wanted.is_none());
            }
        }
        if now.as_ref() == wanted {
            return Ok(true);
        }
        if now.as_ref() != known {
            return Ok(false);
        }
        let at = self.files.at(path);
        let Some(link) = wanted else {
            fs::remove_file(&at)?;
            // A volume has no empty directories. One that is not empty stays.
            let mut above = at.parent();
            while let Some(dir) = above.filter(|dir| *dir != self.files.top) {
                if fs::remove_dir(dir).is_err() {
                    break;
                }
                above = dir.parent();
            }
            return Ok(true);
        };
        let scratch = self.journal.local("scratch");
        match fs::remove_file(&scratch) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        match link {
            Link::Symlink { target } => {
                let target = OsString::from_vec(target.clone());
                std::os::unix::fs::symlink(target, &scratch)?;
            }
            Link::File { id, exec, .. } => {
                let one = self.incoming(&(*id).into(), left);
                if one.exists() {
                    fs::rename(one, &scratch)?;
                } else {
                    // A pass that stopped half way used it up, or the content is
                    // one that was made here.
                    let first = self.incoming(&(*id).into(), 0);
                    let mut from: Box<dyn Read> = match File::open(first) {
                        Ok(file) => Box::new(file),
                        Err(e) if e.kind() == ErrorKind::NotFound => self
                            .journal
                            .store
                            .get(&digest(id.digest_bytes()))
                            .map_err(io::Error::other)?,
                        Err(e) => return Err(e),
                    };
                    let mut to = File::create(&scratch)?;
                    io::copy(&mut from, &mut to)?;
                    to.sync_all()?;
                }
                if *exec {
                    let mut mode = fs::metadata(&scratch)?.permissions();
                    mode.set_mode(mode.mode() | (mode.mode() & 0o444) >> 2);
                    fs::set_permissions(&scratch, mode)?;
                }
            }
            Link::Dir { .. } => unreachable!("a diff names no directories"),
        }
        fs::rename(&scratch, &at)?;
        Ok(true)
    }

    /// Whether everything above `path` is a directory, and no link. With
    /// `make`, those that are missing are made.
    fn parents(&self, path: &RepoPath, make: bool) -> io::Result<bool> {
        let mut at = self.files.top.clone();
        let mut names: Vec<&str> = path.components().collect();
        names.pop();
        for name in names {
            at.push(name);
            match fs::symlink_metadata(&at) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Ok(false),
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                Err(_) if make => fs::create_dir(&at)?,
                Err(_) => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Remove what no longer serves: everything fetched, and once every change
    /// has landed, everything in the store that neither the folder nor the base
    /// is made of.
    fn tidy(&mut self) -> Result<(), Error> {
        clear(&self.journal.local("incoming"))?;
        let roots = {
            let state = self.journal.state();
            if !state.changes.is_empty() {
                return Ok(());
            }
            [state.disk, state.base.root]
        };
        let nodes = Nodes(&self.journal.store);
        let mut keep = HashSet::new();
        for root in roots {
            keep.insert(digest(root.digest_bytes()));
            let mut todo = vec![nodes.get_node::<Link>(&root)?];
            while let Some(link) = todo.pop() {
                if let Link::Dir { id } = link
                    && keep.insert(digest(id.digest_bytes()))
                {
                    let dir: DirNode = nodes.get_node(&id)?;
                    let dirs = dir.entries().values();
                    todo.extend(
                        dirs.filter(|link| matches!(link, Link::Dir { .. }))
                            .cloned(),
                    );
                }
            }
        }
        for blob in self.journal.store.iter_local()? {
            if !keep.contains(&blob.digest) {
                self.journal.store.reclaim(&blob.digest)?;
            }
        }
        Ok(())
    }
}

/// Run `work` in several threads on whatever `feed` hands to the function it is
/// given.
fn in_parallel<T: Send>(
    work: impl Fn(T) -> io::Result<()> + Sync,
    feed: impl FnOnce(&dyn Fn(T)) -> Result<(), Error>,
) -> Result<(), Error> {
    let (add, rest) = mpsc::sync_channel::<T>(4 * SYNCERS);
    let rest = Mutex::new(rest);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..SYNCERS)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Ok(());
                    loop {
                        let next = rest.lock().expect("no worker panics").recv();
                        let Ok(next) = next else {
                            return done;
                        };
                        // After an error the rest is only taken out of the way,
                        // or `feed` would wait forever.
                        if done.is_ok() {
                            done = work(next);
                        }
                    }
                })
            })
            .collect();
        let fed = feed(&|item| add.send(item).expect("the workers wait for more"));
        drop(add);
        // A full disk is a better reason than what came of it.
        workers
            .into_iter()
            .try_for_each(|worker| worker.join().expect("no worker panics"))?;
        fed
    })
}

/// Empty a directory of plain files.
pub(crate) fn clear(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        fs::remove_file(entry?.path())?;
    }
    Ok(())
}

struct Hashed<W> {
    to: W,
    hasher: DigestHasher,
}

impl<W: Write> Write for Hashed<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.to.write(bytes)?;
        self.hasher.write_all(&bytes[..n])?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}
