//! Folding the spool into the working copy with one `Repo::apply`.

use crate::ignored::Ignores;
use crate::spool::{self, At, Meta};
use crate::{Error, Mount, State};
use nessie_repo::{Edit, RepoError, RepoPath};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::PathBuf;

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
            Ok(())
        } else {
            self.repo.apply(&self.workspace, edits).map(drop)
        };
        let mut st = self.lock();
        let rewritten = st.in_flight.take().unwrap_or_default();
        applied?;
        self.settle(&mut st, batch, &rewritten)
    }

    /// A flush for a caller that already holds the mount lock and keeps it.
    pub(crate) fn flush_holding(&self, st: &mut State) -> Result<(), Error> {
        let (edits, batch) = self.collect(st)?;
        if !edits.is_empty() {
            self.repo.apply(&self.workspace, edits)?;
        }
        self.settle(st, batch, &HashSet::new())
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
        if !edits.is_empty() {
            // Written before the repository is called: after a crash the list
            // may name a path that never landed, but never misses one that did.
            let mut changed = st.changed.clone();
            changed.extend(batch.removed.iter().chain(&batch.written).cloned());
            self.spool.save_changed(&changed)?;
        }
        Ok((edits, batch))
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
        st.changed
            .extend(batch.removed.iter().chain(&batch.written).cloned());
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
