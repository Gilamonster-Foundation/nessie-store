//! What a copy remembers, and sending the changes that wait.

use crate::state::{self, Made, State};
use crate::{Error, Remote};
use content_addressable::ContentId;
use content_addressable::store::{NodeStore, NodeStoreExt as _};
use content_addressable::structures::dir_tree::{DirNode, Link};
use nessie_backend_core::CasBackend as _;
use nessie_cas_disk::DiskCas;
use nessie_repo::RepoPath;
use nessie_tree::wire::{Code, Id, VERSION, hash};
use nessie_tree::{Change, Nodes, apply, diff, digest};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File, TryLockError};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How often to ask whether a change has landed before leaving it to the next
/// pass. The wait doubles each time, so this is about twelve seconds.
const ASKS: u32 = 8;
const FIRST_WAIT: Duration = Duration::from_millis(50);

/// The trees, the contents and the changes of one copy. Only one program may
/// have it open.
pub(crate) struct Journal {
    pub(crate) remote: Remote,
    pub(crate) store: DiskCas,
    dir: PathBuf,
    /// Never held while the network is used.
    state: Mutex<State>,
    _lock: File,
}

impl Journal {
    /// Start a copy in the directory `dir`, which must not exist. `budget` is
    /// for one whose contents may go again.
    pub(crate) fn create(remote: Remote, dir: &Path, budget: Option<u64>) -> Result<(), Error> {
        let target = remote.root()?;
        fs::create_dir_all(dir.parent().unwrap_or(dir))?;
        fs::create_dir(dir)?;
        fs::create_dir(dir.join("incoming"))?;
        let store = DiskCas::open(dir.join("store"))?;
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
            budget,
        };
        // Last, so that a directory with a state is complete.
        state::save(&dir.join("state.json"), &state)
    }

    pub(crate) fn open(dir: &Path) -> Result<Self, Error> {
        let lock = File::create(dir.join("lock"))?;
        let mut tries = 20;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                // A program that is about to end still has it, and so has a
                // child process until it runs its own program.
                Err(TryLockError::WouldBlock) if tries > 0 => {
                    tries -= 1;
                    sleep(Duration::from_millis(50));
                }
                Err(TryLockError::WouldBlock) => return Err(Error::InUse(dir.to_owned())),
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
        let state: State = state::load(&dir.join("state.json"))?;
        Ok(Self {
            remote: state.remote.clone(),
            store: DiskCas::open(dir.join("store"))?,
            dir: dir.to_owned(),
            state: Mutex::new(state),
            _lock: lock,
        })
    }

    pub(crate) fn local(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Change the state, and make sure that the disk has it.
    pub(crate) fn edit<T>(&self, work: impl FnOnce(&mut State) -> T) -> Result<T, Error> {
        let mut state = self.state();
        let done = work(&mut state);
        state::save(&self.local("state.json"), &*state)?;
        Ok(done)
    }

    /// Add a change that makes `tree`, unless that is what the last one made.
    /// The caller saves the state.
    pub(crate) fn record(&self, state: &mut State, tree: ContentId) -> Result<(), Error> {
        if tree == state.tree() {
            return Ok(());
        }
        let at = now();
        let change = Nodes(&self.store).put_node(&Change {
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
        Ok(())
    }

    /// Note how a pass ended.
    pub(crate) fn note_end(&self, waiting: Result<usize, &Error>) -> Result<(), Error> {
        self.edit(|state| {
            state.trouble = waiting.err().map(ToString::to_string);
            if waiting.is_ok_and(|waiting| waiting == 0) {
                state.synced = Some(now());
            }
        })
    }

    /// Send every change that waits, oldest first, and wait for each to land.
    /// Returns whether all of them have.
    pub(crate) fn send(&self) -> Result<bool, Error> {
        let waiting = self.waiting();
        if waiting.is_empty() {
            return Ok(true);
        }
        // An earlier pass may have sent some and not heard the answer.
        let pending = self.note_landed(&waiting)?;
        if !pending && self.waiting().len() > 1 {
            self.fold()?;
        }
        // All that is new in one go. Each command is a connection of its own.
        let (base, changes) = {
            let state = self.state();
            (state.base.root, state.changes.clone())
        };
        let mut ids: Vec<Id> = Vec::new();
        let mut from = base;
        for made in &changes {
            if !made.landed {
                ids.push(made.change.into());
                fresh(&Nodes(&self.store), &from, &made.tree, &mut ids)?;
            }
            from = made.tree;
        }
        // One content may be at many paths.
        ids.sort_by_cached_key(Id::to_bytes);
        ids.dedup();
        let missing = self.remote.have(&ids)?;
        if !missing.is_empty() {
            self.remote.put(&missing, |id| self.stored(id))?;
        }
        for made in changes.iter().filter(|made| !made.landed) {
            if !self.submit(&made.change)? {
                return Ok(false);
            }
        }
        // More may have been made meanwhile.
        Ok(self.waiting().is_empty())
    }

    pub(crate) fn waiting(&self) -> Vec<ContentId> {
        self.state().waiting().map(|made| made.change).collect()
    }

    /// Make one change of those that wait, if the trunk has meanwhile changed a
    /// file that they change too.
    ///
    /// The server keeps both sides of a conflict as files. Sent one by one, a
    /// file that was saved ten times offline would leave ten of them there. Only
    /// the last is what its author wants to keep.
    fn fold(&self) -> Result<(), Error> {
        let trunk = self.remote.root()?;
        if trunk == self.state().base {
            return Ok(());
        }
        self.fetch_nodes(&trunk.root)?;
        let mut nodes = Nodes(&self.store);
        let mut guard = self.state();
        let state = &mut *guard;
        let changes = &mut state.changes;
        let first = changes.iter().take_while(|made| made.landed).count();
        let before = first.checked_sub(1).map(|at| changes[at].clone());
        let from = before.as_ref().map_or(state.base.root, |made| made.tree);
        let last = changes.last().expect("more than one waits").clone();
        let ours = diff(&nodes, &from, &last.tree)?;
        let theirs = diff(&nodes, &from, &trunk.root)?;
        let clash = overlap(ours.iter().map(|(path, _)| path), &theirs);
        if !clash {
            return Ok(());
        }
        changes.truncate(first);
        // They may have cancelled out.
        if last.tree != from {
            let change = nodes.put_node(&Change {
                nefs: VERSION,
                base: state.base.commit.clone(),
                previous: before.map(|made| made.change),
                tree: last.tree,
                made: last.at,
            })?;
            changes.push(Made { change, ..last });
        }
        state::save(&self.local("state.json"), state)
    }

    /// Submit one change and wait until it has landed. `false` if it has not
    /// for some time: it may hold a conflict that waits for a person.
    fn submit(&self, change: &ContentId) -> Result<bool, Error> {
        let mut taken = false;
        for ask in 0..ASKS {
            if !taken {
                match self.remote.submit(change) {
                    Ok(_) => taken = true,
                    Err(Error::Refused(refusal)) if refusal.code == Code::Busy => {}
                    Err(e) => return Err(e),
                }
            }
            if taken {
                self.note_landed(&[*change])?;
                if !self.waiting().contains(change) {
                    return Ok(true);
                }
            }
            sleep(FIRST_WAIT * 2_u32.pow(ask));
        }
        Ok(false)
    }

    /// Ask which of `changes` have landed. Returns whether the server holds one
    /// that has not.
    fn note_landed(&self, changes: &[ContentId]) -> Result<bool, Error> {
        let status = self.remote.status(changes)?;
        self.edit(|state| {
            for made in &mut state.changes {
                made.landed |= status.landed.iter().any(|l| l.change == made.change);
            }
        })?;
        Ok(status.pending)
    }

    /// Fetch the directories of the tree `root` that are not here.
    pub(crate) fn fetch_nodes(&self, root: &ContentId) -> Result<(), Error> {
        let disk = self.state().disk;
        self.fetch_missing(&[*root])?;
        let top = |copy: &Self, root| -> Result<ContentId, Error> {
            match Nodes(&copy.store).get_node(root)? {
                Link::Dir { id } => Ok(id),
                _ => Err(Error::Answer(format!("{root} is not a directory"))),
            }
        };
        // One round for each level. Each pair is a directory the folder has,
        // all of which is here, and the one to take its place.
        let mut level = vec![(Some(top(self, &disk)?), top(self, root)?)];
        while !level.is_empty() {
            level.retain(|(old, new)| old.as_ref() != Some(new));
            let ids: Vec<ContentId> = level.iter().map(|(_, new)| *new).collect();
            self.fetch_missing(&ids)?;
            let nodes = Nodes(&self.store);
            let mut next = Vec::new();
            for (old, new) in level {
                let old = match old {
                    Some(id) => nodes.get_node::<DirNode>(&id)?.entries().clone(),
                    None => BTreeMap::new(),
                };
                for (name, link) in nodes.get_node::<DirNode>(&new)?.entries() {
                    let inside = |link: &Link| match link {
                        Link::Dir { id } => Some(*id),
                        _ => None,
                    };
                    if let Some(id) = inside(link) {
                        next.push((old.get(name).and_then(inside), id));
                    }
                }
            }
            level = next;
        }
        Ok(())
    }

    fn fetch_missing(&self, ids: &[ContentId]) -> Result<(), Error> {
        let mut missing: Vec<Id> = Vec::new();
        for id in ids.iter().collect::<HashSet<_>>() {
            if !self.store.has(&digest(id.digest_bytes()))? {
                missing.push((*id).into());
            }
        }
        self.remote.get(&missing, |id, _, bytes| {
            let digest = digest(hash(id).expect("the id of a node"));
            self.store.put_keyed(&digest, bytes).map_err(|e| match e {
                nessie_backend_core::BackendError::InvalidArgument(_) => {
                    Error::Answer(format!("something else was sent as {id}"))
                }
                e => e.into(),
            })
        })
    }

    /// The size and the bytes of something in the local store.
    fn stored(&self, id: &Id) -> io::Result<(u64, Box<dyn Read + Send>)> {
        let digest = digest(hash(id).expect("the copy makes no other ids"));
        let size = self.store.size(&digest).map_err(io::Error::other)?;
        let size = size.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{id} is not in the local store"),
            )
        })?;
        Ok((size, self.store.get(&digest).map_err(io::Error::other)?))
    }
}

/// The nodes and contents that the tree `to` holds and `from` does not. Some
/// may be in `from` elsewhere.
pub(crate) fn fresh<S: NodeStore + ?Sized>(
    store: &S,
    from: &ContentId,
    to: &ContentId,
    ids: &mut Vec<Id>,
) -> Result<(), Error> {
    if from == to {
        return Ok(());
    }
    ids.push((*to).into());
    let (from, to): (Link, Link) = (store.get_node(from)?, store.get_node(to)?);
    let mut todo = vec![(Some(from), to)];
    while let Some((from, to)) = todo.pop() {
        match to {
            Link::File { id, .. } => ids.push(id.into()),
            Link::Symlink { .. } => {}
            Link::Dir { id } => {
                ids.push(id.into());
                let old = match from {
                    Some(Link::Dir { id }) => store.get_node::<DirNode>(&id)?.entries().clone(),
                    _ => BTreeMap::new(),
                };
                for (name, link) in store.get_node::<DirNode>(&id)?.entries() {
                    let was = old.get(name);
                    if was != Some(link) {
                        todo.push((was.cloned(), link.clone()));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Whether any of `ours` is a path that `theirs` changes, or lies above or below
/// one.
// ponytail: every pair is compared. Sort both if thousands ever meet thousands.
pub(crate) fn overlap<'a>(
    mut ours: impl Iterator<Item = &'a RepoPath>,
    theirs: &[(RepoPath, Option<Link>)],
) -> bool {
    ours.any(|ours| {
        theirs
            .iter()
            .any(|(theirs, _)| ours.starts_with(theirs) || theirs.starts_with(ours))
    })
}

pub(crate) fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs().cast_signed())
}
