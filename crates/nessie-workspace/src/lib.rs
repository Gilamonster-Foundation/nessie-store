//! A file-system view of one workspace of a `nessie-store` volume.
//!
//! A file server receives one call per `open`, `write`, `rename` and `remove`.
//! A [`Repo`] wants the opposite: every [`Repo::apply`] rewrites the working
//! copy and adds an entry to the operation log, so a save should be one call,
//! not one per write. A [`Mount`] sits between the two.
//!
//! # The spool
//!
//! Each mount owns a **spool** directory. What a client sees is the
//! repository's working copy with the spool laid over it:
//!
//! - `upper/` holds real files and directories that are newer than the
//!   repository: files being written, files not flushed yet, directories that
//!   are still empty, and ignored files.
//! - `gone/` holds empty marker files. A marker hides the repository entry at
//!   its path, and everything under it.
//! - `meta/` records which `upper` files are symbolic links and which are
//!   executable. No real link is ever created and no permission bit is read,
//!   so the spool works the same on every platform.
//!
//! A write, a remove or a rename of an unflushed file touches only the spool.
//! [`Mount::flush`] folds the spool into the working copy with **one**
//! [`Repo::apply`]. [`Mount::tick`] does that after a quiet period and then
//! calls [`Repo::finish`], so a burst of saves becomes one pending change.
//!
//! The spool is the only state that matters. A new mount over the spool of an
//! old one carries on where it stopped.
//!
//! # Ignored files
//!
//! Editor and desktop debris (`.DS_Store`, `*.swp`, `*~` and the like) and
//! anything a `.gitignore` in the merged view excludes is never flushed. It
//! stays in `upper`, fully usable through the mount. A file the repository
//! already holds is tracked whatever its name.
//!
//! # Times
//!
//! The repository stores no modification times. A file in `upper` reports its
//! real one. A file this mount flushed keeps reporting the time it had when it
//! was flushed, for as long as the mount lives. One that somebody else's
//! change rewrote reports when the mount noticed, which is at the next
//! [`tick`](Mount::tick). Every other repository file reports
//! [`Options::epoch`].
//!
//! # Calling it
//!
//! Every method is synchronous and takes `&self`. A mount is `Send + Sync`.
//! One mutex guards a mount, so its calls run one at a time, but a flush gives
//! the mutex up while the repository works. Mounts of different workspaces
//! share one `Arc<dyn Repo>` and nothing else. Two mounts must not share a
//! spool at the same time.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod error;
mod flush;
mod handles;
mod ignored;
mod names;
mod quiet;
mod spool;
mod types;
mod view;

pub use error::Error;
pub use ignored::NEVER_COMMITTED;
pub use spool::unflushed;
pub use types::{Attrs, DirEntry, Handle, Kind, OpenFlags, Options, SetAttrs};

use handles::Open;
use ignore::gitignore::Gitignore;
use nessie_repo::{ChangeId, CommitId, Repo, RepoPath, WorkspaceId};
use spool::Spool;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Instant, SystemTime};

/// One workspace of one volume, as a file system. See the crate documentation.
pub struct Mount {
    repo: Arc<dyn Repo>,
    workspace: WorkspaceId,
    spool: Spool,
    options: Options,
    built_in: Gitignore,
    /// Held by a flush from start to end, and by every call that takes a name
    /// away (remove, rmdir, rename). A file removed while the repository was
    /// still writing it would come back when that write landed.
    serial: Mutex<()>,
    state: Mutex<State>,
}

/// What a mount keeps in memory. Losing it loses nothing a client saved.
struct State {
    handles: HashMap<u64, Open>,
    next_handle: u64,
    /// The time each file had when it was flushed, or when it was noticed that
    /// somebody else's change rewrote it. See the crate documentation.
    mtimes: HashMap<RepoPath, SystemTime>,
    /// The working copy that `mtimes` was last brought up to.
    seen: CommitId,
    /// While a flush waits for the repository: the paths written meanwhile.
    in_flight: Option<HashSet<RepoPath>>,
    /// Whether anything was written or removed since the last tick.
    touched: bool,
    /// The tick that last saw a write. `None` when there is nothing to finish.
    last_write: Option<Instant>,
    /// The change the working copy held when last seen. A finish that seals
    /// something replaces it, which is how a finish that did nothing is told apart.
    working_change: ChangeId,
}

impl State {
    /// Record a change to the content at `path`.
    fn wrote(&mut self, path: &RepoPath) {
        self.touched = true;
        if let Some(paths) = &mut self.in_flight {
            paths.insert(path.clone());
        }
    }
}

impl Mount {
    /// Mount `workspace` of `repo` over the spool directory `spool`.
    ///
    /// The workspace is created if the volume does not have it. The spool is
    /// created if it is missing. If it is there, everything in it is taken
    /// over: unflushed files and removals.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] if the spool cannot be prepared, [`Error::Repo`] if the
    /// workspace cannot be opened.
    pub fn open(
        repo: Arc<dyn Repo>,
        workspace: WorkspaceId,
        spool: PathBuf,
        options: Options,
    ) -> Result<Self, Error> {
        let opened = repo.open_workspace(&workspace)?;
        let spool = Spool::prepare(&spool)?;
        let state = State {
            handles: HashMap::new(),
            next_handle: 0,
            mtimes: HashMap::new(),
            seen: opened.working_copy.commit,
            in_flight: None,
            // The spool may hold work from before a restart. Saying so costs
            // one look at it after the first quiet period.
            touched: true,
            last_write: None,
            working_change: opened.working_copy.change,
        };
        Ok(Self {
            repo,
            workspace,
            spool,
            options,
            built_in: ignored::built_in()?,
            serial: Mutex::new(()),
            state: Mutex::new(state),
        })
    }

    // A panic in one call must not take the mount away from every other
    // client call: what matters is on disk, in the spool, so a poisoned lock
    // is still good to use.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Take the flush lock. Always before the state lock, never while holding it.
    fn serialize(&self) -> MutexGuard<'_, ()> {
        self.serial.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
