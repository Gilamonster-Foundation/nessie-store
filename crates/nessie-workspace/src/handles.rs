//! Open files: `open`, `read`, `write`, `fsync`, `close`, and the copy that
//! brings a repository file into `upper` before it is changed.

use crate::spool;
use crate::view::Found;
use crate::{Error, Handle, Mount, OpenFlags, State};
use nessie_repo::{EntryKind, RepoPath};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};

pub(crate) enum Open {
    /// A file in `upper`.
    Spool {
        file: File,
        path: RepoPath,
        read: bool,
        write: bool,
        append: bool,
    },
    /// A repository file, read only. `buf` is the content up to the furthest
    /// byte asked for, and `reader` supplies the rest until it runs dry.
    Repo {
        reader: Option<Box<dyn Read + Send>>,
        buf: Vec<u8>,
    },
}

impl State {
    fn handle(&mut self, handle: Handle) -> Result<&mut Open, Error> {
        self.handles
            .get_mut(&handle.0)
            .ok_or_else(|| Error::Invalid(format!("handle {} is not open", handle.0)))
    }

    /// Whether a handle that can write is open on `path`.
    pub(crate) fn is_open_for_write(&self, path: &RepoPath) -> bool {
        self.open_for_write().any(|open| open == path)
    }

    /// The path of every handle that can write.
    pub(crate) fn open_for_write(&self) -> impl Iterator<Item = &RepoPath> {
        self.handles.values().filter_map(|open| match open {
            Open::Spool {
                path, write: true, ..
            } => Some(path),
            _ => None,
        })
    }
}

impl Mount {
    /// Open the file at `path`.
    ///
    /// A handle that writes always writes to a file in the spool. Opening a
    /// repository file for writing without `truncate` first copies its content
    /// there, so writes in place and appends see the old bytes. A conflicted
    /// path opens for writing as an empty file.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] without `create`, or when the parent directory is
    /// missing. [`Error::Exists`] with `create` and `exclusive`.
    /// [`Error::IsADirectory`] for a directory. [`Error::Conflicted`] when a
    /// conflicted path is opened only to read. [`Error::Invalid`] for a
    /// symbolic link: links are not followed.
    pub fn open_file(&self, path: &RepoPath, how: OpenFlags) -> Result<Handle, Error> {
        let mut st = self.lock();
        let writing = how.write || how.append;
        let found = self.look(path)?;
        let open = match &found {
            Some(found) if found.is_dir() => return Err(Error::IsADirectory(path.clone())),
            Some(found) if found.is_link() => {
                return Err(Error::Invalid(format!(
                    "{path}: is a symbolic link, and links are not followed"
                )));
            }
            Some(_) if writing && how.create && how.exclusive => {
                return Err(Error::Exists(path.clone()));
            }
            None if !(writing && how.create) => return Err(Error::NotFound(path.clone())),
            Some(Found::Repo(EntryKind::Conflict)) if !writing => {
                return Err(Error::Conflicted(path.clone()));
            }
            Some(Found::Repo(_)) if !writing => Open::Repo {
                reader: Some(self.repo.read(&self.workspace, path)?),
                buf: Vec::new(),
            },
            _ => {
                if writing {
                    self.bring_up(&st, path, found.as_ref(), how.truncate)?;
                    st.wrote(path);
                }
                let file = OpenOptions::new()
                    .read(how.read || !writing)
                    .write(writing)
                    .truncate(writing && how.truncate)
                    .open(spool::fs_path(&self.spool.upper, path)?)?;
                Open::Spool {
                    file,
                    path: path.clone(),
                    read: how.read || !writing,
                    write: writing,
                    append: how.append,
                }
            }
        };
        st.next_handle += 1;
        let handle = Handle(st.next_handle);
        st.handles.insert(handle.0, open);
        Ok(handle)
    }

    /// Make sure `upper` holds a file at `path`: create it if the merged view
    /// has none, copy it up if only the repository has it.
    pub(crate) fn bring_up(
        &self,
        st: &State,
        path: &RepoPath,
        found: Option<&Found>,
        empty: bool,
    ) -> Result<(), Error> {
        match found {
            Some(Found::Repo(kind)) => self.copy_up(st, path, kind, empty),
            Some(_) => Ok(()),
            None => {
                self.require_parent(path)?;
                // A crash between removing a file and its `meta` entry leaves
                // the entry behind. It must not turn this file into a link.
                spool::unmark(&self.spool.meta, path)?;
                File::create(self.spool.upper_slot(path)?)?;
                Ok(())
            }
        }
    }

    /// Copy the repository file at `path` into `upper`, or start it empty.
    ///
    /// The copy is built outside `upper` and moved in whole: a crash halfway
    /// must not leave a cut-off file that the next flush would save over the
    /// real one.
    fn copy_up(
        &self,
        st: &State,
        path: &RepoPath,
        kind: &EntryKind,
        empty: bool,
    ) -> Result<(), Error> {
        let mut copy = File::create(&self.spool.scratch)?;
        let mut executable = false;
        if let EntryKind::File { executable: x, .. } = kind {
            executable = *x;
            if !empty {
                io::copy(&mut self.repo.read(&self.workspace, path)?, &mut copy)?;
                // Opening a file does not change it. Only a write moves its
                // time, or an editor would see every file it opens as modified.
                copy.set_modified(self.attrs(st, path, &Found::Repo(kind.clone())).mtime)?;
            }
        }
        drop(copy);
        fs::rename(&self.spool.scratch, self.spool.upper_slot(path)?)?;
        if executable {
            spool::mark(&self.spool.meta, path, b"x")?;
        }
        Ok(())
    }

    /// Read up to `len` bytes at `offset`. Fewer come back at the end of the
    /// file, and none past it.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a handle that is not open or cannot read.
    pub fn read(&self, handle: Handle, offset: u64, len: usize) -> Result<Vec<u8>, Error> {
        let mut st = self.lock();
        let mut out = Vec::new();
        match st.handle(handle)? {
            Open::Spool {
                file, read: true, ..
            } => {
                file.seek(SeekFrom::Start(offset))?;
                file.take(len as u64).read_to_end(&mut out)?;
            }
            Open::Spool { .. } => {
                return Err(Error::Invalid("the handle is not open for reading".into()));
            }
            // ponytail: a repository file read through a handle is held in
            // memory up to the furthest byte read. Spool it to disk instead if
            // files larger than memory are ever served.
            Open::Repo { reader, buf } => {
                let start = usize::try_from(offset).unwrap_or(usize::MAX);
                let end = start.saturating_add(len);
                if let Some(source) = reader.as_mut().filter(|_| buf.len() < end) {
                    let want = (end - buf.len()) as u64;
                    if (source.take(want).read_to_end(buf)? as u64) < want {
                        *reader = None;
                    }
                }
                out.extend_from_slice(&buf[start.min(buf.len())..end.min(buf.len())]);
            }
        }
        Ok(out)
    }

    /// Write all of `data` at `offset`, or at the end for an append handle.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a handle that is not open or cannot write.
    pub fn write(&self, handle: Handle, offset: u64, data: &[u8]) -> Result<(), Error> {
        let mut st = self.lock();
        let Open::Spool {
            file,
            write: true,
            append,
            ..
        } = st.handle(handle)?
        else {
            return Err(Error::Invalid("the handle is not open for writing".into()));
        };
        file.seek(if *append {
            SeekFrom::End(0)
        } else {
            SeekFrom::Start(offset)
        })?;
        file.write_all(data)?;
        st.touched = true;
        Ok(())
    }

    /// Make what was written through `handle` durable in the spool. This does
    /// not flush to the repository.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a handle that is not open.
    pub fn fsync(&self, handle: Handle) -> Result<(), Error> {
        let file = match self.lock().handle(handle)? {
            Open::Spool {
                file, write: true, ..
            } => file.try_clone()?,
            _ => return Ok(()),
        };
        // Without the lock: nobody else has to wait for the disk.
        #[cfg(target_os = "macos")]
        // What a program gets from `fsync` on a local disk there. `sync_all` also
        // has the drive write out all it holds, which takes ten times as long.
        rustix::fs::fsync(&file).map_err(io::Error::from)?;
        #[cfg(not(target_os = "macos"))]
        file.sync_all()?;
        Ok(())
    }

    /// Close `handle`. A file that was open for writing can now be flushed.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a handle that is not open.
    pub fn close(&self, handle: Handle) -> Result<(), Error> {
        let mut st = self.lock();
        st.handle(handle)?;
        if let Some(Open::Spool { write: true, .. }) = st.handles.remove(&handle.0) {
            // The quiet period runs from here: the last flush skipped this file.
            st.touched = true;
        }
        Ok(())
    }
}
