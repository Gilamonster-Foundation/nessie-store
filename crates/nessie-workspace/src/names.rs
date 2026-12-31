//! Calls that change names and attributes: `remove`, `mkdir`, `rmdir`,
//! `rename`, `symlink`, `set_attrs`.

use crate::handles::Open;
use crate::spool::{self, At};
use crate::view::Found;
use crate::{Error, Kind, Mount, SetAttrs, State};
use nessie_repo::{Edit, EntryKind, RepoPath};
use std::fs::{self, OpenOptions};

/// Where `path` ends up when `from` is renamed to `to`, if it moves at all.
fn moved(path: &RepoPath, from: &RepoPath, to: &RepoPath) -> Option<RepoPath> {
    let rest = path
        .starts_with(from)
        .then(|| &path.as_str()[from.as_str().len()..])?;
    RepoPath::parse(&format!("{}{rest}", to.as_str())).ok()
}

impl Mount {
    /// Hide the repository entry at `path` until a flush removes it.
    fn hide(&self, path: &RepoPath) -> Result<(), Error> {
        spool::mark(&self.spool.gone, path, b"")?;
        // The repository drops a directory with its last entry. The client
        // removed one name, not the directory, so the directory stays.
        self.spool.upper_slot(path)?;
        Ok(())
    }

    /// Remove the file or link at `path`.
    ///
    /// A file only the spool holds is deleted. A repository file is hidden
    /// now and removed from the repository by the next flush.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], or [`Error::IsADirectory`].
    pub fn remove(&self, path: &RepoPath) -> Result<(), Error> {
        let _serial = self.serialize();
        let mut st = self.lock();
        match self.look(path)? {
            None => return Err(Error::NotFound(path.clone())),
            Some(found) if found.is_dir() => return Err(Error::IsADirectory(path.clone())),
            Some(Found::UpperFile { .. }) => self.spool.remove_upper_file(path)?,
            Some(_) => {}
        }
        if self
            .repo_kind(path)?
            .is_some_and(|kind| kind != EntryKind::Dir)
        {
            self.hide(path)?;
        }
        st.mtimes.remove(path);
        st.touched = true;
        Ok(())
    }

    /// Create the directory `path`. It lives in the spool until a file is
    /// flushed into it: the repository cannot hold an empty directory.
    ///
    /// # Errors
    ///
    /// [`Error::Exists`]. [`Error::NotFound`] or [`Error::NotADirectory`] for
    /// the parent.
    pub fn mkdir(&self, path: &RepoPath) -> Result<(), Error> {
        let _st = self.lock();
        if self.look(path)?.is_some() {
            return Err(Error::Exists(path.clone()));
        }
        self.require_parent(path)?;
        fs::create_dir_all(spool::fs_path(&self.spool.upper, path)?)?;
        Ok(())
    }

    /// Remove the directory `path`, which must be empty in the merged view.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], [`Error::NotADirectory`], [`Error::NotEmpty`], or
    /// [`Error::Invalid`] for the root.
    pub fn rmdir(&self, path: &RepoPath) -> Result<(), Error> {
        let _serial = self.serialize();
        let mut st = self.lock();
        if path.is_root() {
            return Err(Error::Invalid("the root cannot be removed".to_owned()));
        }
        if !self.list(&st, path)?.is_empty() {
            return Err(Error::NotEmpty(path.clone()));
        }
        if matches!(spool::at(&self.spool.upper, path)?, At::Dir) {
            fs::remove_dir(spool::fs_path(&self.spool.upper, path)?)?;
        }
        // The repository still has the directory when files in it are hidden
        // but not flushed. One marker for the directory replaces theirs.
        if matches!(self.repo_kind(path)?, Some(EntryKind::Dir)) {
            self.hide(path)?;
            st.touched = true;
        }
        Ok(())
    }

    /// Move `from` to `to`, replacing a file or link already at `to`. A
    /// directory moves with everything under it. A directory at `to` is never
    /// replaced.
    ///
    /// Renaming something the repository does not hold yet is a rename inside
    /// the spool and costs the repository nothing: an editor's "write a
    /// temporary file, rename it over the target" stays one flush. When the
    /// repository holds `from`, the spool is flushed and the rename is applied
    /// to the repository directly.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for `from` or the parent of `to`.
    /// [`Error::IsADirectory`] when `to` is a directory.
    /// [`Error::NotADirectory`] when a directory is moved onto a file.
    /// [`Error::Invalid`] for the root, or a directory moved into itself.
    pub fn rename(&self, from: &RepoPath, to: &RepoPath) -> Result<(), Error> {
        let _serial = self.serialize();
        let mut st = self.lock();
        if from.is_root() || to.is_root() || (to != from && to.starts_with(from)) {
            return Err(Error::Invalid(format!("{from} cannot be moved to {to}")));
        }
        let source = self.look(from)?;
        let source = source.ok_or_else(|| Error::NotFound(from.clone()))?;
        if from == to {
            return Ok(());
        }
        self.require_parent(to)?;
        match self.look(to)? {
            Some(target) if target.is_dir() => return Err(Error::IsADirectory(to.clone())),
            Some(_) if source.is_dir() => return Err(Error::NotADirectory(to.clone())),
            _ => {}
        }
        if self.repo_kind(from)?.is_some() {
            self.rename_in_repo(&mut st, from, to)?;
        }
        self.spool.move_upper(from, to)?;
        for open in st.handles.values_mut() {
            if let Open::Spool { path, .. } = open
                && let Some(new) = moved(path, from, to)
            {
                *path = new;
            }
        }
        st.touched = true;
        Ok(())
    }

    /// Rename an entry the repository holds.
    ///
    /// ponytail: this keeps the mount locked across the repository calls, so
    /// that no write can land between the flush and the rename and be left at
    /// the old name. Release the lock and reconcile afterwards if a rename of
    /// tracked files ever has to run beside heavy writes on the same mount.
    fn rename_in_repo(&self, st: &mut State, from: &RepoPath, to: &RepoPath) -> Result<(), Error> {
        self.flush_holding(st)?;
        // The flush removes hidden files, and with the last one its directory.
        if self.repo_kind(from)?.is_none() {
            return Ok(());
        }
        let mut changed = st.changed.clone();
        changed.extend([from.clone(), to.clone()]);
        self.spool.save_changed(&changed)?;
        let edit = Edit::Rename {
            from: from.clone(),
            to: to.clone(),
        };
        self.repo.apply(&self.workspace, vec![edit])?;
        st.changed = changed;
        let timed: Vec<RepoPath> = st.mtimes.keys().cloned().collect();
        for old in timed {
            if let Some(new) = moved(&old, from, to)
                && let Some(time) = st.mtimes.remove(&old)
            {
                st.mtimes.insert(new, time);
            }
        }
        Ok(())
    }

    /// Create a symbolic link at `path` that points at `target`. The target is
    /// stored as written and never followed.
    ///
    /// # Errors
    ///
    /// [`Error::Exists`]. [`Error::NotFound`] or [`Error::NotADirectory`] for
    /// the parent. [`Error::Invalid`] for an empty target.
    pub fn symlink(&self, path: &RepoPath, target: &str) -> Result<(), Error> {
        let mut st = self.lock();
        if target.is_empty() {
            return Err(Error::Invalid("a link needs a target".to_owned()));
        }
        if self.look(path)?.is_some() {
            return Err(Error::Exists(path.clone()));
        }
        self.require_parent(path)?;
        fs::write(self.spool.upper_slot(path)?, target)?;
        spool::mark(&self.spool.meta, path, b"l")?;
        st.wrote(path);
        Ok(())
    }

    /// Change the length, the modification time or the executable bit of the
    /// file at `path`.
    ///
    /// A new time for a repository file is remembered by this mount and costs
    /// nothing. A new length or bit copies the file into the spool. Times and
    /// bits of directories and links are not kept, and setting them is
    /// accepted and ignored.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`]. [`Error::IsADirectory`] or [`Error::Invalid`] when
    /// a length is set on a directory or a link.
    pub fn set_attrs(&self, path: &RepoPath, attrs: SetAttrs) -> Result<(), Error> {
        let mut st = self.lock();
        let found = self.look(path)?;
        let found = found.ok_or_else(|| Error::NotFound(path.clone()))?;
        let now = self.attrs(&st, path, &found);
        match (now.kind, attrs.size) {
            (Kind::File, _) => {}
            (Kind::Dir, Some(_)) => return Err(Error::IsADirectory(path.clone())),
            (Kind::Symlink, Some(_)) => {
                return Err(Error::Invalid(format!(
                    "{path}: a link has no length to set"
                )));
            }
            _ => return Ok(()),
        }
        let changes = attrs.size.is_some_and(|size| size != now.size)
            || attrs.executable.is_some_and(|x| x != now.executable);
        if matches!(found, Found::Repo(_)) && !changes {
            if let Some(time) = attrs.mtime {
                st.mtimes.insert(path.clone(), time);
            }
            return Ok(());
        }
        self.bring_up(&st, path, Some(&found), false)?;
        let file = OpenOptions::new()
            .write(true)
            .open(spool::fs_path(&self.spool.upper, path)?)?;
        if let Some(size) = attrs.size {
            file.set_len(size)?;
        }
        match attrs.executable {
            Some(true) => spool::mark(&self.spool.meta, path, b"x")?,
            Some(false) => spool::unmark(&self.spool.meta, path)?,
            None => {}
        }
        if let Some(time) = attrs.mtime {
            file.set_modified(time)?;
        }
        if changes {
            st.wrote(path);
        }
        Ok(())
    }
}
