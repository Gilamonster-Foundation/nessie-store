//! A volume as a mounted drive: every name is there at once, and a content
//! comes when it is first read.

use crate::journal::{Journal, fresh, overlap};
use crate::state::{self, State};
use crate::view::{View, absent};
use crate::{Error, Remote, Report};
use content_addressable::ContentId;
use content_addressable::store::NodeStoreExt as _;
use content_addressable::structures::dir_tree::Link;
use nessie_backend_core::{BackendError, CasBackend as _, Digest, ReclaimableCas as _};
use nessie_repo::{RepoPath, WorkspaceId};
use nessie_tree::wire::{Id, Root, hash};
use nessie_tree::{Nodes, apply, diff, digest};
use nessie_workspace::{Mount, Options};
use std::collections::{BTreeSet, HashSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

/// With a file that is read, the small ones after it in its directory are
/// fetched too: whoever reads one often reads the next, and each fetch is a
/// connection of its own.
const SMALL: u64 = 256 * 1024;
const AHEAD: u64 = 8 * 1024 * 1024;
const AHEAD_FILES: usize = 1_000;

/// How long a read waits for its content. After that the program is told to ask
/// again, so a large file does not look like a server that has died.
const WAIT: Duration = Duration::from_secs(5);

/// A volume whose contents are fetched when they are read, and removed again
/// when they take more room than they may.
pub struct Drive {
    pub(crate) view: Arc<View>,
    pub(crate) mount: Mount,
    /// Whether the last try to reach the server failed. Then a content that is
    /// not here is an error at once, and nobody waits for a network.
    offline: AtomicBool,
    /// Goes up with every trunk that is taken over.
    pub(crate) shown: AtomicU64,
    /// The contents on their way.
    coming: Mutex<HashSet<Id>>,
    arrived: Condvar,
    /// Whether contents were added since the room they take was last checked.
    grew: AtomicBool,
    kept: Mutex<Kept>,
}

/// The contents that are kept whatever room they take.
#[derive(Default)]
struct Kept {
    /// For which tree, and for which pins, `contents` was made.
    of: Option<(ContentId, BTreeSet<String>)>,
    contents: HashSet<Digest>,
}

/// Why a content is not here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Absent {
    /// It is still on its way.
    Coming,
    /// There is no way to get it now.
    Unreachable,
}

/// The directory beside `folder` that holds what a drive remembers. It cannot
/// be inside, because `folder` shows the volume.
pub(crate) fn beside(folder: &Path) -> Option<PathBuf> {
    let name = folder.file_name()?.to_str()?;
    Some(folder.with_file_name(format!(".{name}.nefs")))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Drive {
    /// Prepare `folder` to show a volume, keeping at most `budget` bytes of its
    /// contents here. Nothing is mounted yet.
    ///
    /// What it remembers goes into a directory beside the folder, named
    /// `.NAME.nefs`.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if there is such a directory already. Otherwise as
    /// [`sync`](Self::sync).
    pub fn create(remote: Remote, folder: &Path, budget: u64) -> Result<Self, Error> {
        remote.check()?;
        let dir = beside(folder)
            .ok_or_else(|| Error::Invalid(format!("{} has no usable name", folder.display())))?;
        if dir.exists() {
            let why = format!("{} is there already", dir.display());
            return Err(Error::Invalid(why));
        }
        Journal::create(remote, &dir, Some(budget))?;
        Self::open(folder)
    }

    /// Open what [`create`](Self::create) prepared.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] if nothing was prepared for `folder`. [`Error::InUse`]
    /// if another program has it open.
    pub fn open(folder: &Path) -> Result<Self, Error> {
        let dir = beside(folder).filter(|dir| dir.join("state.json").exists());
        let dir = dir.ok_or_else(|| {
            Error::Invalid(format!("{} is not a drive of a volume", folder.display()))
        })?;
        let journal = Journal::open(&dir)?;
        let spool = journal.local("spool");
        let used = state::load(&journal.local("used.json")).unwrap_or_default();
        let view = Arc::new(View::new(journal, used));
        let mut options = Options::new(SystemTime::now());
        options.quiet = Duration::from_secs(2);
        let me = WorkspaceId::new("me", "drive").map_err(|e| Error::Invalid(e.to_string()))?;
        Ok(Self {
            mount: Mount::open(view.clone(), me, spool, options)?,
            view,
            offline: AtomicBool::new(false),
            shown: AtomicU64::new(0),
            coming: Mutex::default(),
            arrived: Condvar::new(),
            grew: AtomicBool::new(true),
            kept: Mutex::default(),
        })
    }

    /// Take in what was saved, once nothing was written for two seconds. Call
    /// this about every second. It needs no network. Returns whether there is a
    /// new change to send.
    ///
    /// # Errors
    ///
    /// The local disk failed. Nothing is lost, and the next call tries again.
    pub fn tick(&self, now: Instant) -> Result<bool, Error> {
        Ok(self.mount.tick(now)?.is_some())
    }

    /// Send the changes that wait, and show the trunk as it is now.
    ///
    /// # Errors
    ///
    /// [`Error::Unreachable`] without a network. Everything that was saved
    /// stays, and everything that is here can still be read.
    pub fn sync(&self) -> Result<Report, Error> {
        let done = self.pass();
        let unreachable = matches!(done, Err(Error::Unreachable(_)));
        self.offline.store(unreachable, Ordering::Relaxed);
        let journal = &self.view.journal;
        journal.note_end(done.as_ref().map(|report| report.waiting))?;
        state::save(&journal.local("used.json"), &*self.view.used())?;
        done
    }

    fn pass(&self) -> Result<Report, Error> {
        let journal = &self.view.journal;
        let mut report = Report::default();
        let before = journal.waiting().len();
        let all = journal.send()?;
        report.waiting = journal.waiting().len();
        report.landed = before.saturating_sub(report.waiting);
        if all {
            let target = journal.remote.root()?;
            journal.fetch_nodes(&target.root)?;
            // Before the trunk is shown: a `.gitignore` that is not here would
            // keep the next save from being taken in.
            self.fetch_kept(&target.root)?;
            report.received = self
                .mount
                .while_still(|unfinished| self.take_over(&target, unfinished))??;
        }
        self.make_room()?;
        Ok(report)
    }

    /// Show the trunk `target` and make it the base of later changes, unless
    /// there is something of the user's that has to be sent first. Returns how
    /// many files that changed.
    fn take_over(&self, target: &Root, unfinished: &[RepoPath]) -> Result<usize, Error> {
        let journal = &self.view.journal;
        let state = journal.state();
        let State { disk, base, .. } = &*state;
        let first = state.fetching.is_some();
        if !first && (target == base || state.waiting().next().is_some() || *disk != state.tree()) {
            return Ok(0);
        }
        let theirs = diff(&Nodes(&journal.store), disk, &target.root)?;
        drop(state);
        if overlap(unfinished.iter(), &theirs) {
            return Ok(0);
        }
        // The state is the same: only a mount that is still could change it.
        journal.edit(|state| {
            state.base = target.clone();
            state.disk = target.root;
            state.changes.clear();
            state.fetching = None;
        })?;
        self.shown.fetch_add(1, Ordering::Relaxed);
        Ok(theirs.len())
    }

    /// Do `work`, which reads the file at `path`, and fetch the content if it
    /// turns out not to be here.
    pub(crate) fn with_content<T>(
        self: &Arc<Self>,
        path: &RepoPath,
        work: impl Fn() -> Result<T, nessie_workspace::Error>,
    ) -> Result<Result<T, nessie_workspace::Error>, Absent> {
        // The trunk may move in between, and then it is another content.
        for _ in 0..3 {
            match work() {
                Err(nessie_workspace::Error::Repo(e)) if absent(&e) => self.fetch(path)?,
                done => return Ok(done),
            }
        }
        Err(Absent::Unreachable)
    }

    fn fetch(self: &Arc<Self>, path: &RepoPath) -> Result<(), Absent> {
        let tree = self.view.journal.state().disk;
        let Ok(Some(Link::File { id, .. })) = self.view.at(&tree, path) else {
            return Ok(());
        };
        let blob = digest(id.digest_bytes());
        let id = Id::from(id);
        let mut coming = lock(&self.coming);
        if !coming.contains(&id) {
            if self.offline.load(Ordering::Relaxed) {
                return Err(Absent::Unreachable);
            }
            let mut ids = vec![id];
            ids.extend(self.ahead(&tree, path).into_iter().filter(|i| *i != id));
            ids.retain(|id| coming.insert(*id));
            let drive = self.clone();
            std::thread::spawn(move || {
                if let Err(Error::Unreachable(_)) = drive.fetch_all(&ids, false) {
                    drive.offline.store(true, Ordering::Relaxed);
                }
                lock(&drive.coming).retain(|id| !ids.contains(id));
                drive.arrived.notify_all();
            });
        }
        let waited = self
            .arrived
            .wait_timeout_while(coming, WAIT, |coming| coming.contains(&id));
        let (coming, waited) = waited.unwrap_or_else(PoisonError::into_inner);
        drop(coming);
        match self.view.journal.store.has(&blob) {
            Ok(true) => Ok(()),
            _ if waited.timed_out() => Err(Absent::Coming),
            _ => Err(Absent::Unreachable),
        }
    }

    /// The small files after `path` in its directory that are not here.
    fn ahead(&self, tree: &ContentId, path: &RepoPath) -> Vec<Id> {
        let (Some(parent), Some(name)) = (path.parent(), path.name()) else {
            return Vec::new();
        };
        let Ok(Some(Link::Dir { id })) = self.view.at(tree, &parent) else {
            return Vec::new();
        };
        let Ok(dir) = self.view.dir(&id) else {
            return Vec::new();
        };
        let after = (Bound::Excluded(name), Bound::Unbounded);
        let (mut ids, mut room) = (Vec::new(), AHEAD);
        for link in dir
            .entries()
            .range::<str, _>(after)
            .take(AHEAD_FILES)
            .map(|(_, l)| l)
        {
            if let Link::File { id, size, .. } = link
                && *size <= SMALL
                && !self.holds(&digest(id.digest_bytes()))
            {
                let Some(left) = room.checked_sub(*size) else {
                    break;
                };
                room = left;
                ids.push((*id).into());
            }
        }
        ids
    }

    fn holds(&self, blob: &Digest) -> bool {
        self.view.journal.store.has(blob).unwrap_or(false)
    }

    /// Fetch `ids`. Those to `keep` are on the disk for sure when this returns.
    fn fetch_all(&self, ids: &[Id], keep: bool) -> Result<(), Error> {
        let journal = &self.view.journal;
        journal.remote.get(ids, |id, _, bytes| {
            let blob = digest(hash(id).expect("the id of a content"));
            // Before it is here, or it might be the first to go.
            self.view.note_use(&blob);
            self.grew.store(true, Ordering::Relaxed);
            let put = if keep {
                journal.store.put_keyed(&blob, bytes)
            } else {
                journal.store.put_replaceable(&blob, bytes)
            };
            put.map_err(|e| match e {
                BackendError::InvalidArgument(_) => {
                    Error::Answer(format!("something else was sent as {id}"))
                }
                e => Error::from(e),
            })?;
            // Who waits for this one need not wait for the rest.
            lock(&self.coming).remove(id);
            self.arrived.notify_all();
            Ok(())
        })
    }

    /// Note that the file at `path` was read.
    pub(crate) fn was_read(&self, path: &RepoPath) {
        let tree = self.view.journal.state().disk;
        if let Ok(Some(Link::File { id, .. })) = self.view.at(&tree, path) {
            self.view.note_use(&digest(id.digest_bytes()));
        }
    }

    /// Fetch the files of `tree` that are always kept: those under a pin, and
    /// every `.gitignore`, which a save is checked against.
    fn fetch_kept(&self, tree: &ContentId) -> Result<(), Error> {
        let journal = &self.view.journal;
        let pins = pins(&journal.local("pins.json"));
        let mut kept = lock(&self.kept);
        if kept.of.as_ref() == Some(&(*tree, pins.clone())) {
            return Ok(());
        }
        let mut nodes = Nodes(&journal.store);
        let empty = apply(&mut nodes, None, &[])?;
        let (mut contents, mut missing) = (HashSet::new(), Vec::new());
        for (path, link) in diff(&nodes, &empty, tree)? {
            if let Some(Link::File { id, .. }) = link
                && (path.name() == Some(".gitignore") || is_under(&pins, path.as_str()))
            {
                let blob = digest(id.digest_bytes());
                if !self.holds(&blob) && !contents.contains(&blob) {
                    missing.push(id.into());
                }
                contents.insert(blob);
            }
        }
        self.fetch_all(&missing, true)?;
        *kept = Kept {
            of: Some((*tree, pins)),
            contents,
        };
        self.grew.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Remove the contents that were not used for longest until the rest fits.
    /// Only a pass that reached the server does this: nothing goes that could not
    /// be fetched again.
    /// What has not landed, and what is pinned, stays whatever room it takes.
    fn make_room(&self) -> Result<(), Error> {
        if !self.grew.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        let journal = &self.view.journal;
        let _still = self
            .view
            .sweep
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let (mut blobs, state) = (journal.store.iter_local()?, journal.state().clone());
        let mut room: u64 = blobs.iter().map(|blob| blob.size_bytes).sum();
        let budget = state.budget.unwrap_or(u64::MAX);
        if room <= budget {
            return Ok(());
        }
        let keep = self.needed(&state)?;
        let mut used = self.view.used();
        blobs.sort_by_cached_key(|blob| used.get(&blob.digest.to_string()).copied());
        for blob in blobs {
            if room <= budget {
                break;
            }
            if !keep.contains(&blob.digest) {
                journal.store.reclaim(&blob.digest)?;
                used.remove(&blob.digest.to_string());
                room -= blob.size_bytes;
            }
        }
        Ok(())
    }

    /// Everything that must stay: the directories of the trees in use, what is
    /// new in a change that has not landed, and what is pinned.
    fn needed(&self, state: &State) -> Result<HashSet<Digest>, Error> {
        let nodes = Nodes(&self.view.journal.store);
        let mut keep = lock(&self.kept).contents.clone();
        let mut add = |ids: Vec<Id>| keep.extend(ids.iter().filter_map(hash).map(digest));
        let mut from = state.base.root;
        for made in &state.changes {
            let mut ids = vec![made.change.into()];
            if !made.landed {
                fresh(&nodes, &from, &made.tree, &mut ids)?;
            }
            add(ids);
            from = made.tree;
        }
        let mut ids = Vec::new();
        fresh(&nodes, &from, &state.disk, &mut ids)?;
        add(ids);
        let trees = state.changes.iter().map(|made| made.tree);
        for root in trees.chain([state.base.root, state.disk]) {
            keep.insert(digest(root.digest_bytes()));
            let mut todo = vec![nodes.get_node::<Link>(&root)?];
            while let Some(link) = todo.pop() {
                if let Link::Dir { id } = link
                    && keep.insert(digest(id.digest_bytes()))
                {
                    let dir = self.view.dir(&id).map_err(nessie_tree::Error::from)?;
                    if let Some(Link::File { id, .. }) = dir.entries().get(".gitignore") {
                        keep.insert(digest(id.digest_bytes()));
                    }
                    let dirs = dir.entries().values();
                    todo.extend(dirs.filter(|l| matches!(l, Link::Dir { .. })).cloned());
                }
            }
        }
        Ok(keep)
    }
}

/// The paths a user asked to keep here. An empty one is the whole volume.
pub(crate) fn pins(file: &Path) -> BTreeSet<String> {
    state::load(file).unwrap_or_default()
}

fn is_under(pins: &BTreeSet<String>, path: &str) -> bool {
    pins.iter().any(|pin| {
        let rest = path.strip_prefix(pin.as_str());
        rest.is_some_and(|rest| pin.is_empty() || rest.is_empty() || rest.starts_with('/'))
    })
}

/// Keep everything at or below `path` of the drive at `folder` here, or with
/// `keep` false stop doing so. The next pass acts on it.
///
/// # Errors
///
/// [`Error::Invalid`] if `folder` is no drive, or `path` no path of a volume.
pub fn pin(folder: &Path, path: &str, keep: bool) -> Result<(), Error> {
    let dir = beside(folder).filter(|dir| dir.join("state.json").exists());
    let none = || Error::Invalid(format!("{} is not a drive of a volume", folder.display()));
    let file = dir.ok_or_else(none)?.join("pins.json");
    let path: RepoPath = path
        .trim_matches('/')
        .parse()
        .map_err(nessie_tree::Error::from)?;
    let mut pins = pins(&file);
    if keep {
        pins.insert(path.to_string());
    } else {
        pins.remove(path.as_str());
    }
    state::save(&file, &pins)
}
