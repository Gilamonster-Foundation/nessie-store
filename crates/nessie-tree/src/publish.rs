//! Bringing the published tree up to the trunk.

use crate::{Error, Nodes, apply};
use content_addressable::structures::dir_tree::Link;
use content_addressable::{ContentId, RawContentId};
use nessie_backend_core::CasBackend;
use nessie_cas_disk::DiskCas;
use nessie_repo::{CommitId, Delta, EntryKind, Repo};
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// How far back to look for a commit that is already published, before
/// building the tree from nothing.
const LOOK_BACK: usize = 1000;

/// How many threads store contents.
const WRITERS: usize = 16;

/// A trunk commit and the root of its tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    /// The commit.
    pub commit: CommitId,
    /// The root of its tree.
    pub root: ContentId,
}

/// The published trees of one volume, in one directory:
///
/// ```text
/// <dir>/blobs/              every tree node and file content, by its hash
/// <dir>/roots/<commit id>   the root of that commit's tree, as text
/// ```
pub struct Trees {
    blobs: DiskCas,
    roots: PathBuf,
    /// One build at a time. Two would do the same work twice.
    building: Mutex<()>,
    /// One submitted change at a time.
    pub(crate) submitting: Mutex<()>,
}

impl Trees {
    /// Open the trees under `dir`, creating it if it is missing.
    ///
    /// # Errors
    ///
    /// [`Error::Blobs`] or [`Error::Io`] if the directories cannot be prepared.
    pub fn open(dir: &Path) -> Result<Self, Error> {
        let roots = dir.join("roots");
        fs::create_dir_all(&roots)?;
        Ok(Self {
            blobs: DiskCas::open(dir.join("blobs"))?,
            roots,
            building: Mutex::new(()),
            submitting: Mutex::new(()),
        })
    }

    /// Where the nodes and the contents are.
    #[must_use]
    pub fn blobs(&self) -> &dyn CasBackend {
        &self.blobs
    }

    /// The root of `commit`'s tree, if it has been published.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] if the record cannot be read or does not hold an id.
    pub fn root_of(&self, commit: &CommitId) -> Result<Option<ContentId>, Error> {
        match fs::read_to_string(self.roots.join(commit.to_string())) {
            Ok(text) => match text.trim().parse() {
                Ok(root) => Ok(Some(root)),
                Err(e) => Err(io::Error::new(ErrorKind::InvalidData, format!("{e}")).into()),
            },
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Publish the tree of the trunk as it is now. If it is published already,
    /// this only looks it up.
    ///
    /// The contents are stored first, then the nodes that name them, then the
    /// root. So whatever is published is whole, and a build that stopped half
    /// way is taken up by the next one.
    ///
    /// # Errors
    ///
    /// See [`Error`].
    pub fn publish(&self, repo: &dyn Repo) -> Result<Published, Error> {
        let _one = self.building.lock().unwrap_or_else(PoisonError::into_inner);
        let commit = repo.trunk()?;
        if let Some(root) = self.root_of(&commit)? {
            return Ok(Published { commit, root });
        }
        let mut before = None;
        for earlier in repo.trunk_log(LOOK_BACK)? {
            if let Some(root) = self.root_of(&earlier.id)? {
                before = Some((earlier.id, root));
                break;
            }
        }
        let deltas = repo.diff(before.as_ref().map(|(id, _)| id), &commit)?;
        // Every content is synced to disk, so storing them one after another
        // spends nearly all its time waiting for the disk.
        let share = deltas.len().div_ceil(WRITERS).max(1);
        let changes = std::thread::scope(|scope| {
            let writers: Vec<_> = deltas
                .chunks(share)
                .map(|some| {
                    let commit = &commit;
                    scope.spawn(move || {
                        some.iter()
                            .map(|delta| Ok((delta.path.clone(), self.link(repo, commit, delta)?)))
                            .collect::<Result<Vec<_>, Error>>()
                    })
                })
                .collect();
            let mut changes = Vec::with_capacity(deltas.len());
            for writer in writers {
                let done = writer
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                changes.extend(done?);
            }
            Ok::<_, Error>(changes)
        })?;
        let before = before.as_ref().map(|(_, root)| root);
        let root = apply(&mut Nodes(&self.blobs), before, &changes)?;
        // Moved into place whole: a name under `roots` always holds an id.
        let scratch = self.roots.join("new");
        fs::write(&scratch, format!("{root}\n"))?;
        fs::rename(&scratch, self.roots.join(commit.to_string()))?;
        Ok(Published { commit, root })
    }

    /// What a tree holds at the path of `delta`, with its content stored.
    fn link(
        &self,
        repo: &dyn Repo,
        commit: &CommitId,
        delta: &Delta,
    ) -> Result<Option<Link>, Error> {
        Ok(match &delta.now {
            None => None,
            Some(EntryKind::Symlink { target }) => Some(Link::Symlink {
                target: target.clone().into_bytes(),
            }),
            Some(EntryKind::File { size, executable }) => {
                let mut content = repo.read_at(commit, &delta.path)?;
                let digest = self.blobs.put(&mut content)?;
                let hash = digest.as_bytes().try_into();
                Some(Link::File {
                    id: RawContentId::from_blake3_digest(hash.expect("BLAKE3 is 32 bytes")),
                    size: *size,
                    also: BTreeSet::new(),
                    exec: *executable,
                })
            }
            Some(EntryKind::Conflict | EntryKind::Dir) => {
                return Err(Error::Conflicted(delta.path.clone()));
            }
        })
    }
}
