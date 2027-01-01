//! A copy of a volume in a folder, and one pass over it.

use crate::files::Files;
use crate::scan::scan;
use crate::state::{self, LOCAL, Made, State};
use crate::{Error, Remote};
use content_addressable::ContentId;
use content_addressable::store::NodeStoreExt as _;
use content_addressable::structures::dir_tree::Link;
use nessie_backend_core::{BackendError, CasBackend as _};
use nessie_cas_disk::DiskCas;
use nessie_tree::wire::VERSION;
use nessie_tree::{Change, Nodes, apply, diff, digest};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A folder that holds a volume. Only one may be open at a time for each.
pub struct Copy {
    pub(crate) state: State,
    pub(crate) files: Files,
    pub(crate) store: DiskCas,
    /// The files of the tree last listed, because most passes find it the same.
    known: Option<(ContentId, Arc<BTreeMap<String, Link>>)>,
    /// Held as long as this exists.
    _lock: Lock,
}

/// What one pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    /// Files of the user's that were taken into a change.
    pub captured: usize,
    /// Changes that landed on the trunk.
    pub landed: usize,
    /// Files that the trunk changed here.
    pub received: usize,
    /// Changes that the server has and has not landed, or that come after one.
    pub waiting: usize,
}

/// Where a copy stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    /// The server and the volume.
    pub remote: Remote,
    /// The trunk commit the folder was brought up to.
    pub base: String,
    /// When a pass last reached its end, in seconds since 1970.
    pub synced: Option<i64>,
    /// Why the last pass did not.
    pub trouble: Option<String>,
    /// Changes that are not on the trunk yet. They exist only here, or wait on
    /// the server.
    pub waiting: usize,
    /// When the oldest of them was made.
    pub waiting_since: Option<i64>,
    /// Files that changed since the last pass, and are in no change yet.
    pub changed: Vec<String>,
    /// Files of the trunk that are not here, because something else is there.
    pub in_the_way: BTreeSet<String>,
    /// What cannot be sent, and why.
    pub left_out: BTreeMap<String, String>,
}

/// The right to change a copy.
struct Lock(File);

impl Lock {
    fn take(file: &Path, copy: &Path) -> Result<Self, Error> {
        let lock = File::create(file)?;
        match lock.try_lock() {
            Ok(()) => Ok(Self(lock)),
            Err(TryLockError::WouldBlock) => Err(Error::InUse(copy.to_owned())),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing the file is not enough: a child process has it open too, until
        // it runs its own program.
        let _ = self.0.unlock();
    }
}

impl Copy {
    /// Make `folder` a copy of a volume. It must be empty, or not exist.
    ///
    /// This asks the server for the trunk and fetches nothing yet. The first
    /// [`sync`](Self::sync) does.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if the folder holds something. Otherwise as `sync`.
    pub fn create(remote: Remote, folder: &Path) -> Result<Self, Error> {
        remote.check()?;
        let target = remote.root()?;
        fs::create_dir_all(folder)?;
        if fs::read_dir(folder)?.next().is_some() {
            let why = format!("{} is not empty", folder.display());
            return Err(Error::Invalid(why));
        }
        let local = folder.join(LOCAL);
        fs::create_dir(&local)?;
        fs::create_dir(local.join("incoming"))?;
        let store = DiskCas::open(local.join("store"))?;
        let empty = apply(&mut Nodes(&store), None, &[])?;
        let state = State {
            remote,
            base: target.clone(),
            changes: Vec::new(),
            disk: empty,
            fetching: Some(target),
            in_the_way: BTreeSet::new(),
            synced: None,
            trouble: None,
        };
        // Last, so that a folder with a state is complete.
        state::save(&local.join("state.json"), &state)?;
        Self::open(folder)
    }

    /// Open the copy that `folder` is in.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if it is in none. [`Error::InUse`] if another program
    /// has it open.
    pub fn open(folder: &Path) -> Result<Self, Error> {
        let top = find(folder)?;
        let lock = Lock::take(&top.join(LOCAL).join("lock"), &top)?;
        Ok(Self {
            state: state::load(&top.join(LOCAL).join("state.json"))?,
            files: Files::open(&top),
            store: DiskCas::open(top.join(LOCAL).join("store"))?,
            known: None,
            _lock: lock,
        })
    }

    /// One pass: take in what the user changed, send it, and bring the folder up
    /// to the trunk. A file that changed less than `quiet` ago waits for a later
    /// pass.
    ///
    /// # Errors
    ///
    /// [`Error::Unreachable`] without a network. The user's changes were taken
    /// in by then, so the folder is free to change again. Every error leaves the
    /// copy such that the next pass carries on.
    pub fn sync(&mut self, quiet: Duration) -> Result<Report, Error> {
        let done = self.pass(quiet);
        self.state.trouble = done.as_ref().err().map(ToString::to_string);
        if done.as_ref().is_ok_and(|report| report.waiting == 0) {
            self.state.synced = Some(now());
        }
        self.save()?;
        done
    }

    fn pass(&mut self, quiet: Duration) -> Result<Report, Error> {
        // First finish what was begun. Until then the folder is between two
        // trunks, and what differs is not all the user's doing.
        let mut report = Report::default();
        if let Some(target) = self.state.fetching.clone() {
            report.received = self.bring_up_to(target)?;
        }
        report.captured = self.capture(quiet)?;
        let before = self.state.waiting().count();
        let all = self.send()?;
        report.waiting = self.state.waiting().count();
        report.landed = before - report.waiting;
        if all {
            let target = self.state.remote.root()?;
            report.received += self.bring_up_to(target)?;
        }
        Ok(report)
    }

    /// Take what the user changed since the last pass into one change. This
    /// needs no network.
    fn capture(&mut self, quiet: Duration) -> Result<usize, Error> {
        let known = self.known()?;
        let found = scan(&mut self.files, &known, &self.state.in_the_way, quiet)?;
        let mut changes = Vec::with_capacity(found.changes.len());
        for (path, link) in found.changes {
            if let Some(Link::File { id, .. }) = &link {
                let id = digest(id.digest_bytes());
                let mut from = match File::open(self.files.at(&path)) {
                    Ok(from) => from,
                    // Gone again. The next pass sees what became of it.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                };
                match self.store.put_keyed(&id, &mut from) {
                    Ok(()) => {}
                    // It changed while it was read, and will be looked at again.
                    Err(BackendError::InvalidArgument(_)) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            changes.push((path, link));
        }
        let new: BTreeSet<&str> = changes.iter().map(|(path, _)| path.as_str()).collect();
        self.files
            .save(|path| known.contains_key(path) || new.contains(path))?;
        if changes.is_empty() {
            return Ok(0);
        }

        let mut nodes = Nodes(&self.store);
        let state = &mut self.state;
        let disk = apply(&mut nodes, Some(&state.disk), &changes)?;
        let before = state.tree();
        let tree = apply(&mut nodes, Some(&before), &changes)?;
        if tree != before {
            let at = now();
            let change = nodes.put_node(&Change {
                nefs: VERSION,
                base: state.base.commit.clone(),
                previous: state.changes.last().map(|made| made.change),
                tree,
                made: at,
            })?;
            state.changes.push(Made {
                change,
                tree,
                at,
                landed: false,
            });
        }
        state.disk = disk;
        self.save()?;
        Ok(changes.len())
    }

    /// Every file the folder held when it was last looked at.
    pub(crate) fn known(&mut self) -> Result<Arc<BTreeMap<String, Link>>, Error> {
        match &self.known {
            Some((tree, files)) if *tree == self.state.disk => Ok(files.clone()),
            _ => {
                let files = Arc::new(known(&self.store, &self.state)?);
                self.known = Some((self.state.disk, files.clone()));
                Ok(files)
            }
        }
    }

    pub(crate) fn local(&self, name: &str) -> PathBuf {
        self.files.top.join(LOCAL).join(name)
    }

    pub(crate) fn save(&self) -> Result<(), Error> {
        state::save(&self.local("state.json"), &self.state)
    }
}

impl Status {
    /// Where the copy that `folder` is in stands. This asks no server, and works
    /// while another program syncs the copy.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if the folder is in no copy. Otherwise the folder
    /// could not be read.
    pub fn of(folder: &Path) -> Result<Self, Error> {
        let top = find(folder)?;
        // A pass that ends meanwhile sweeps the tree that was being read.
        Self::read(&top).or_else(|_| Self::read(&top))
    }

    fn read(top: &Path) -> Result<Self, Error> {
        let state: State = state::load(&top.join(LOCAL).join("state.json"))?;
        let store = DiskCas::open_to_read(top.join(LOCAL).join("store"));
        let mut files = Files::open(top);
        // While the folder is between two trunks, what differs says nothing.
        let found = if state.fetching.is_some() {
            crate::scan::Scan::default()
        } else {
            let known = known(&store, &state)?;
            scan(&mut files, &known, &state.in_the_way, Duration::ZERO)?
        };
        let waiting_since = state.waiting().next().map(|made| made.at);
        let changed = found.changes.iter().map(|(path, _)| path.to_string());
        Ok(Self {
            base: state.base.commit.clone(),
            synced: state.synced,
            trouble: state.trouble.clone(),
            waiting: state.waiting().count(),
            waiting_since,
            changed: changed.collect(),
            in_the_way: state.in_the_way,
            left_out: found.left_out,
            remote: state.remote,
        })
    }
}

fn known(store: &DiskCas, state: &State) -> Result<BTreeMap<String, Link>, Error> {
    let mut nodes = Nodes(store);
    let empty = apply(&mut nodes, None, &[])?;
    let files = diff(&nodes, &empty, &state.disk)?.into_iter();
    Ok(files
        .filter_map(|(path, link)| Some((path.as_str().to_owned(), link?)))
        .collect())
}

/// The top of the copy that `folder` is in.
fn find(folder: &Path) -> Result<PathBuf, Error> {
    let folder = folder.canonicalize()?;
    let top = folder
        .ancestors()
        .find(|dir| dir.join(LOCAL).join("state.json").exists());
    let none = || Error::Invalid(format!("{} is not in a copy of a volume", folder.display()));
    top.map(Path::to_owned).ok_or_else(none)
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs().cast_signed())
}
