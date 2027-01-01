//! A copy of a volume in a folder, and one pass over it.

use crate::drive::{beside, pins};
use crate::files::Files;
use crate::journal::Journal;
use crate::scan::scan;
use crate::state::{self, LOCAL, State};
use crate::{Error, Remote};
use content_addressable::ContentId;
use content_addressable::structures::dir_tree::Link;
use nessie_backend_core::{BackendError, CasBackend as _, ReclaimableCas as _};
use nessie_cas_disk::DiskCas;
use nessie_tree::{Nodes, apply, diff, digest};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// A folder that holds a volume. Only one may be open at a time for each.
pub struct Copy {
    pub(crate) journal: Journal,
    pub(crate) files: Files,
    /// The files of the tree last listed, because most passes find it the same.
    known: Option<(ContentId, Arc<BTreeMap<String, Link>>)>,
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
    /// For a mounted drive: what it keeps here.
    pub kept: Option<Kept>,
}

/// What a mounted drive keeps on this computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Kept {
    /// The bytes it takes, directories included.
    pub bytes: u64,
    /// The bytes it may take. What waits to be sent, and what is pinned, may go
    /// over it.
    pub budget: u64,
    /// The paths that are always kept. An empty one is the whole volume.
    pub pins: BTreeSet<String>,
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
        fs::create_dir_all(folder)?;
        if fs::read_dir(folder)?.next().is_some() {
            let why = format!("{} is not empty", folder.display());
            return Err(Error::Invalid(why));
        }
        Journal::create(remote, &folder.join(LOCAL), None)?;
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
        Ok(Self {
            journal: Journal::open(&top.join(LOCAL))?,
            files: Files::open(&top),
            known: None,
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
        self.journal
            .note_end(done.as_ref().map(|report| report.waiting))?;
        done
    }

    fn pass(&mut self, quiet: Duration) -> Result<Report, Error> {
        // First finish what was begun. Until then the folder is between two
        // trunks, and what differs is not all the user's doing.
        let mut report = Report::default();
        let fetching = self.journal.state().fetching.clone();
        if let Some(target) = fetching {
            report.received = self.bring_up_to(target)?;
        }
        report.captured = self.capture(quiet)?;
        let before = self.journal.waiting().len();
        let all = self.journal.send()?;
        report.waiting = self.journal.waiting().len();
        report.landed = before - report.waiting;
        if all {
            let target = self.journal.remote.root()?;
            report.received += self.bring_up_to(target)?;
        }
        Ok(report)
    }

    /// Take what the user changed since the last pass into one change. This
    /// needs no network.
    fn capture(&mut self, quiet: Duration) -> Result<usize, Error> {
        let known = self.known()?;
        let in_the_way = self.journal.state().in_the_way.clone();
        let found = scan(&mut self.files, &known, &in_the_way, quiet)?;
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
                match self.journal.store.put_keyed(&id, &mut from) {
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

        let mut nodes = Nodes(&self.journal.store);
        self.journal.edit(|state| {
            let tree = apply(&mut nodes, Some(&state.tree()), &changes)?;
            state.disk = apply(&mut nodes, Some(&state.disk), &changes)?;
            self.journal.record(state, tree)
        })??;
        Ok(changes.len())
    }

    /// Every file the folder held when it was last looked at.
    pub(crate) fn known(&mut self) -> Result<Arc<BTreeMap<String, Link>>, Error> {
        let tree = self.journal.state().disk;
        match &self.known {
            Some((known, files)) if *known == tree => Ok(files.clone()),
            _ => {
                let files = Arc::new(known(&self.journal.store, &tree)?);
                self.known = Some((tree, files.clone()));
                Ok(files)
            }
        }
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
        let top = find(folder).or_else(|e| {
            let folder = std::path::absolute(folder)?;
            let mut dirs = folder.ancestors().filter_map(beside);
            dirs.find(|dir| dir.join("state.json").exists()).ok_or(e)
        })?;
        // A pass that ends meanwhile sweeps the tree that was being read.
        Self::read(&top).or_else(|_| Self::read(&top))
    }

    fn read(top: &Path) -> Result<Self, Error> {
        let inside = top.join(LOCAL);
        let drive = !inside.exists();
        let dir = if drive { top } else { &inside };
        let state: State = state::load(&dir.join("state.json"))?;
        let store = DiskCas::open_to_read(dir.join("store"));
        // While the folder is between two trunks, what differs says nothing.
        let found = if drive || state.fetching.is_some() {
            crate::scan::Scan::default()
        } else {
            let known = known(&store, &state.disk)?;
            let mut files = Files::open(top);
            scan(&mut files, &known, &state.in_the_way, Duration::ZERO)?
        };
        let kept = match state.budget {
            Some(budget) => Some(Kept {
                bytes: store.iter_local()?.iter().map(|blob| blob.size_bytes).sum(),
                budget,
                pins: pins(&dir.join("pins.json")),
            }),
            None => None,
        };
        let mut changed: BTreeSet<_> = found.changes.into_iter().map(|(p, _)| p).collect();
        if drive {
            // Saved, and not in a change yet.
            changed = nessie_workspace::unflushed(&dir.join("spool"))?;
            changed.extend(
                diff(&Nodes(&store), &state.tree(), &state.disk)?
                    .into_iter()
                    .map(|c| c.0),
            );
        }
        let waiting_since = state.waiting().next().map(|made| made.at);
        Ok(Self {
            base: state.base.commit.clone(),
            synced: state.synced,
            trouble: state.trouble.clone(),
            waiting: state.waiting().count(),
            waiting_since,
            changed: changed.iter().map(ToString::to_string).collect(),
            in_the_way: state.in_the_way,
            left_out: found.left_out,
            remote: state.remote,
            kept,
        })
    }
}

fn known(store: &DiskCas, tree: &ContentId) -> Result<BTreeMap<String, Link>, Error> {
    let mut nodes = Nodes(store);
    let empty = apply(&mut nodes, None, &[])?;
    let files = diff(&nodes, &empty, tree)?.into_iter();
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
