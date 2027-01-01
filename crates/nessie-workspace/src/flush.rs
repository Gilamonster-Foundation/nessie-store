//! Folding the spool into the working copy with one `Repo::apply`.

use crate::ignored::Ignores;
use crate::spool::{self, At, Meta};
use crate::{Error, Mount, State};
use nessie_repo::{Edit, RepoError, RepoPath, Workspace};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::PathBuf;
use std::time::SystemTime;

/// The paths one flush sends, kept to tidy the spool once it has landed.
#[derive(Default)]
pub(crate) struct Batch {
    removed: Vec<RepoPath>,
    written: Vec<RepoPath>,
}

/// A spool file that is opened when the repository starts to read it and
/// closed at its end, so a batch of thousands of files holds one open at a time.
struct Lazy {
    path: PathBuf,
    file: Option<File>,
    done: bool,
}

impl Read for Lazy {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        let file = match &mut self.file {
            Some(file) => file,
            None => self.file.insert(File::open(&self.path)?),
        };
        let n = file.read(buf)?;
        if n == 0 {
            self.done = true;
            self.file = None;
        }
        Ok(n)
    }
}

impl Mount {
    /// Fold the spool into the repository's working copy: one
    /// [`Repo::apply`](nessie_repo::Repo::apply) that removes every hidden
    /// path and writes every file and link in `upper` that is not ignored and
    /// not open for writing. What was sent is then deleted from the spool.
    ///
    /// A file written again while the repository was working stays in the
    /// spool for the next flush. If the repository refuses the batch, the
    /// spool is left as it was. With nothing to send, the repository is not
    /// called.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] from the spool, or whatever the repository refused with.
    pub fn flush(&self) -> Result<(), Error> {
        let _serial = self.serialize();
        self.flush_serialized()
    }

    /// A flush that gives the mount lock up while the repository works. The
    /// caller holds the flush lock.
    pub(crate) fn flush_serialized(&self) -> Result<(), Error> {
        let (edits, batch) = {
            let mut st = self.lock();
            let collected = self.collect(&st)?;
            st.in_flight = Some(HashSet::new());
            collected
        };
        let applied = if edits.is_empty() {
            Ok(None)
        } else {
            self.repo.apply(&self.workspace, edits).map(Some)
        };
        let mut st = self.lock();
        let rewritten = st.in_flight.take().unwrap_or_default();
        if let Some(applied) = applied? {
            self.notice(&mut st, &applied, &batch)?;
        }
        self.settle(&mut st, batch, &rewritten)
    }

    /// A flush for a caller that already holds the mount lock and keeps it.
    pub(crate) fn flush_holding(&self, st: &mut State) -> Result<(), Error> {
        let (edits, batch) = self.collect(st)?;
        if !edits.is_empty() {
            let applied = self.repo.apply(&self.workspace, edits)?;
            self.notice(st, &applied, &batch)?;
        }
        self.settle(st, batch, &HashSet::new())
    }

    /// Do `work` at a moment when nobody reads or writes through this mount. It
    /// is given the paths that were written, removed or opened for writing and
    /// are not in the repository yet.
    ///
    /// This is for a repository that moves its own working copies. It must not
    /// change a file under somebody who has not finished writing to it: their
    /// version would then replace one they never saw.
    ///
    /// `work` must not call the mount.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] if the spool cannot be read.
    pub fn while_still<T>(&self, work: impl FnOnce(&[RepoPath]) -> T) -> Result<T, Error> {
        let _serial = self.serialize();
        let mut st = self.lock();
        let (_, mut batch) = self.collect(&st)?;
        batch.written.append(&mut batch.removed);
        batch.written.extend(st.open_for_write().cloned());
        let done = work(&batch.written);
        // At once: the repository may drop what it held before.
        let workspace = self.repo.open_workspace(&self.workspace)?;
        self.notice(&mut st, &workspace, &Batch::default())?;
        Ok(done)
    }

    fn in_repo(&self, path: &RepoPath) -> Result<bool, Error> {
        match self.repo.entry(&self.workspace, path) {
            Ok(_) => Ok(true),
            Err(RepoError::NotFound(_)) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Read the spool into a batch of edits. Removals come first: a new file
    /// may stand where a removed directory was.
    //
    // ponytail: this walks the spool and asks the repository about markers
    // and ignored names with the mount locked. Walk outside the lock and
    // re-check the open handles under it if large spools ever stall clients.
    fn collect(&self, st: &State) -> Result<(Vec<Edit>, Batch), Error> {
        let (mut edits, mut batch) = (Vec::new(), Batch::default());
        let mut dirs = vec![RepoPath::root()];
        while let Some(dir) = dirs.pop() {
            for child in spool::children(&self.spool.gone, &dir)? {
                if child.md.is_dir() {
                    dirs.push(child.path);
                } else if self.in_repo(&child.path)? {
                    edits.push(Edit::Remove {
                        path: child.path.clone(),
                    });
                    batch.removed.push(child.path);
                } else {
                    // The repository lost the path some other way, such as a
                    // rebase. Removing nothing would fail the whole batch.
                    spool::unmark(&self.spool.gone, &child.path)?;
                }
            }
        }
        let mut ignores = Ignores::new(self);
        let mut dirs = vec![RepoPath::root()];
        while let Some(dir) = dirs.pop() {
            for child in spool::children(&self.spool.upper, &dir)? {
                let (path, is_dir) = (child.path, child.md.is_dir());
                // An ignored directory the repository does not have is skipped
                // whole. One it has may hold tracked files, so look inside.
                if (!is_dir && st.is_open_for_write(&path))
                    || (ignores.matches(&path, is_dir)? && !self.in_repo(&path)?)
                {
                    continue;
                }
                if is_dir {
                    dirs.push(path);
                    continue;
                }
                let file = spool::fs_path(&self.spool.upper, &path)?;
                edits.push(match self.spool.meta_of(&path)? {
                    Meta::Link => Edit::Symlink {
                        path: path.clone(),
                        target: fs::read_to_string(file)?,
                    },
                    meta => Edit::Write {
                        path: path.clone(),
                        contents: Box::new(Lazy {
                            path: file,
                            file: None,
                            done: false,
                        }),
                        executable: meta == Meta::Exec,
                    },
                });
                batch.written.push(path);
            }
        }
        Ok((edits, batch))
    }

    /// Give a new time to every file that is not what it was when the mount last
    /// looked, except those of `own`. An editor that has one open learns from
    /// the time that its buffer is out of date.
    ///
    /// The caller holds the flush lock, or a flush would be taken for somebody
    /// else's work.
    pub(crate) fn notice(&self, st: &mut State, now: &Workspace, own: &Batch) -> Result<(), Error> {
        let commit = &now.working_copy.commit;
        if st.seen == *commit {
            return Ok(());
        }
        let changed = match self.repo.diff(Some(&st.seen), commit) {
            Ok(changed) => changed,
            // Pruned since. What changed cannot be told any more.
            Err(RepoError::UnknownCommit(_)) => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        let own: HashSet<&RepoPath> = own.written.iter().collect();
        let time = SystemTime::now();
        for delta in changed.iter().filter(|delta| !own.contains(&delta.path)) {
            if delta.now.is_some() {
                st.mtimes.insert(delta.path.clone(), time);
            } else {
                st.mtimes.remove(&delta.path);
            }
        }
        st.seen = commit.clone();
        Ok(())
    }

    /// Delete from the spool what the repository now holds. `rewritten` are
    /// the paths written while it worked: the repository may have read them
    /// half way, so they stay and go again with the next flush.
    fn settle(
        &self,
        st: &mut State,
        batch: Batch,
        rewritten: &HashSet<RepoPath>,
    ) -> Result<(), Error> {
        for path in &batch.removed {
            spool::unmark(&self.spool.gone, path)?;
        }
        for path in batch.written.iter().filter(|p| !rewritten.contains(*p)) {
            if let At::File(md) = spool::at(&self.spool.upper, path)? {
                if let Ok(time) = md.modified() {
                    st.mtimes.insert(path.clone(), time);
                }
                self.spool.remove_upper_file(path)?;
                // The repository holds these directories now.
                spool::prune(&self.spool.upper, path);
            }
        }
        Ok(())
    }
}
