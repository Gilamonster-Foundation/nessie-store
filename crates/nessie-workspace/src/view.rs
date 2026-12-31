//! The merged view: the repository's working copy under the spool.

use crate::spool::{self, At, Meta};
use crate::{Attrs, DirEntry, Error, Kind, Mount, State};
use nessie_repo::{EntryKind, RepoError, RepoPath};
use std::collections::BTreeMap;
use std::fs;

/// What the merged view holds at a path, and which layer supplied it.
pub(crate) enum Found {
    UpperFile { md: fs::Metadata, meta: Meta },
    UpperDir,
    Repo(EntryKind),
}

impl Found {
    pub(crate) fn is_dir(&self) -> bool {
        matches!(self, Self::UpperDir | Self::Repo(EntryKind::Dir))
    }

    pub(crate) fn is_link(&self) -> bool {
        matches!(
            self,
            Self::UpperFile {
                meta: Meta::Link,
                ..
            } | Self::Repo(EntryKind::Symlink { .. })
        )
    }
}

impl Mount {
    /// What the repository holds at `path`, unless a marker hides it.
    pub(crate) fn repo_kind(&self, path: &RepoPath) -> Result<Option<EntryKind>, Error> {
        if matches!(spool::at(&self.spool.gone, path)?, At::File(_) | At::Under) {
            return Ok(None);
        }
        match self.repo.entry(&self.workspace, path) {
            Ok(entry) => Ok(Some(entry.kind)),
            Err(RepoError::NotFound(_)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// What the merged view holds at `path`. `upper` wins over the repository.
    pub(crate) fn look(&self, path: &RepoPath) -> Result<Option<Found>, Error> {
        Ok(match spool::at(&self.spool.upper, path)? {
            At::File(md) => Some(Found::UpperFile {
                md,
                meta: self.spool.meta_of(path)?,
            }),
            At::Dir => Some(Found::UpperDir),
            At::Under => return Err(Error::NotADirectory(path.clone())),
            At::Missing => self.repo_kind(path)?.map(Found::Repo),
        })
    }

    /// Check that `path` is a directory in the merged view.
    pub(crate) fn require_dir(&self, path: &RepoPath) -> Result<(), Error> {
        match self.look(path)? {
            None => Err(Error::NotFound(path.clone())),
            Some(found) if !found.is_dir() => Err(Error::NotADirectory(path.clone())),
            Some(_) => Ok(()),
        }
    }

    /// Check that a new entry may be made at `path`: its parent is a directory.
    pub(crate) fn require_parent(&self, path: &RepoPath) -> Result<(), Error> {
        let parent = path
            .parent()
            .ok_or_else(|| Error::Invalid("the root cannot be created or replaced".to_owned()))?;
        self.require_dir(&parent)
    }

    pub(crate) fn attrs(&self, st: &State, path: &RepoPath, found: &Found) -> Attrs {
        let epoch = self.options.epoch;
        let flushed = || st.mtimes.get(path).copied().unwrap_or(epoch);
        let (kind, size, executable, mtime) = match found {
            Found::UpperFile { md, meta } => (
                if *meta == Meta::Link {
                    Kind::Symlink
                } else {
                    Kind::File
                },
                md.len(),
                *meta == Meta::Exec,
                md.modified().unwrap_or(epoch),
            ),
            // A directory in `upper` comes and goes with what is flushed, so
            // its own time would jump about. Every directory gets the epoch.
            Found::UpperDir | Found::Repo(EntryKind::Dir) => (Kind::Dir, 0, false, epoch),
            Found::Repo(EntryKind::File { size, executable }) => {
                (Kind::File, *size, *executable, flushed())
            }
            Found::Repo(EntryKind::Symlink { target }) => {
                (Kind::Symlink, target.len() as u64, false, flushed())
            }
            Found::Repo(EntryKind::Conflict) => (Kind::File, 0, false, epoch),
        };
        Attrs {
            kind,
            size,
            mtime,
            executable,
        }
    }

    pub(crate) fn list(&self, st: &State, dir: &RepoPath) -> Result<Vec<DirEntry>, Error> {
        self.require_dir(dir)?;
        let mut names = BTreeMap::new();
        if matches!(self.repo_kind(dir)?, Some(EntryKind::Dir)) {
            for entry in self.repo.list(&self.workspace, dir)? {
                let child = dir.join(&entry.name)?;
                if !matches!(spool::at(&self.spool.gone, &child)?, At::File(_)) {
                    let attrs = self.attrs(st, &child, &Found::Repo(entry.kind));
                    names.insert(entry.name, attrs);
                }
            }
        }
        for child in spool::children(&self.spool.upper, dir)? {
            let found = if child.md.is_dir() {
                Found::UpperDir
            } else {
                Found::UpperFile {
                    meta: self.spool.meta_of(&child.path)?,
                    md: child.md,
                }
            };
            let name = child.path.name().unwrap_or_default().to_owned();
            names.insert(name, self.attrs(st, &child.path, &found));
        }
        Ok(names
            .into_iter()
            .map(|(name, attrs)| DirEntry { name, attrs })
            .collect())
    }

    /// The attributes of `path`. A link is reported, not followed.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], or [`Error::NotADirectory`] if a parent is a file.
    pub fn stat(&self, path: &RepoPath) -> Result<Attrs, Error> {
        let st = self.lock();
        let found = self.look(path)?;
        let found = found.ok_or_else(|| Error::NotFound(path.clone()))?;
        Ok(self.attrs(&st, path, &found))
    }

    /// The entries of directory `dir`, ordered by name.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], or [`Error::NotADirectory`].
    pub fn read_dir(&self, dir: &RepoPath) -> Result<Vec<DirEntry>, Error> {
        let st = self.lock();
        self.list(&st, dir)
    }

    /// Where the symbolic link at `path` points, as it was written.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], or [`Error::Invalid`] if `path` is not a link.
    pub fn read_link(&self, path: &RepoPath) -> Result<String, Error> {
        let _st = self.lock();
        match self.look(path)? {
            None => Err(Error::NotFound(path.clone())),
            Some(Found::UpperFile {
                meta: Meta::Link, ..
            }) => Ok(fs::read_to_string(spool::fs_path(
                &self.spool.upper,
                path,
            )?)?),
            Some(Found::Repo(EntryKind::Symlink { target })) => Ok(target),
            Some(_) => Err(Error::Invalid(format!("{path}: not a symbolic link"))),
        }
    }
}
