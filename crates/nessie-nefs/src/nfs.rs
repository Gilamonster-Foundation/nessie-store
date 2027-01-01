//! A drive over NFS version 3, for the computer it runs on.
//!
//! Every Mac can mount this with nothing installed, and a folder mounted that
//! way is a folder to every program. The server listens on the loopback address
//! only, and answers one request to mount. File handles hold a secret, so
//! another user of the computer cannot make one up.

use crate::drive::{Absent, Drive};
use async_trait::async_trait;
use nessie_nfsserve::nfs::{
    fattr3, fileid3, filename3, ftype3, nfs_fh3, nfspath3, nfsstat3, nfstime3, sattr3, set_mode3,
    set_mtime, set_size3, specdata3,
};
use nessie_nfsserve::tcp::{NFSTcp as _, NFSTcpListener};
use nessie_nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use nessie_repo::RepoPath;
use nessie_workspace::{Attrs, Error, Handle, Kind, OpenFlags, SetAttrs};
use std::collections::HashMap;
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::task::JoinHandle;

const ROOT: fileid3 = 1;

/// How many files are open at most. macOS allows a program 256, and the store,
/// the connections and `ssh` need some too.
const OPEN: usize = 100;

/// A drive that is being served.
pub struct Served {
    face: Arc<Face>,
    /// Where it can be mounted, on the loopback address.
    pub port: u16,
    listening: JoinHandle<io::Result<()>>,
}

struct Face {
    drive: Arc<Drive>,
    /// Part of every file handle.
    secret: [u8; 16],
    closed: AtomicBool,
    owner: (u32, u32),
    names: Mutex<Names>,
    open: Mutex<OpenFiles>,
    /// Which trunk the files that are only read were opened on.
    shown: Mutex<u64>,
    /// The directories being listed. A listing goes on with what it began with,
    /// whatever happens to the directory meanwhile.
    lists: Mutex<HashMap<fileid3, (Rows, Instant)>>,
}

/// One line of a listing.
#[derive(Clone)]
struct Row {
    id: fileid3,
    name: String,
    attrs: Attrs,
}

type Rows = Arc<Vec<Row>>;

/// By number, and whether it can be written. With each when it was last used.
type OpenFiles = HashMap<(fileid3, bool), (Handle, Instant)>;

/// The number of every path that was ever asked for. Numbers are not used again.
struct Names {
    paths: HashMap<fileid3, RepoPath>,
    ids: HashMap<RepoPath, fileid3>,
    last: fileid3,
}

impl Names {
    fn id(&mut self, path: &RepoPath) -> fileid3 {
        if let Some(id) = self.ids.get(path) {
            return *id;
        }
        self.last += 1;
        self.ids.insert(path.clone(), self.last);
        self.paths.insert(self.last, path.clone());
        self.last
    }

    fn forget(&mut self, path: &RepoPath) -> Option<fileid3> {
        let id = self.ids.remove(path)?;
        self.paths.remove(&id);
        Some(id)
    }

    /// A file keeps its number when it moves, and so does all that is below it.
    fn moved(&mut self, from: &RepoPath, to: &RepoPath) {
        self.forget(to);
        let below = self.ids.keys().filter(|path| path.starts_with(from));
        for path in below.cloned().collect::<Vec<_>>() {
            let new = format!("{to}{}", &path.as_str()[from.as_str().len()..]);
            if let (Some(id), Ok(new)) = (self.ids.remove(&path), new.parse::<RepoPath>()) {
                self.paths.insert(id, new.clone());
                self.ids.insert(new, id);
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Serve `drive` on a free port of the loopback address, in the background.
///
/// # Errors
///
/// The address cannot be used.
pub async fn serve(drive: Arc<Drive>) -> Result<Served, crate::Error> {
    let mut secret = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut secret)?;
    let meta = std::fs::metadata(drive.view.journal.local("state.json"))?;
    let root = RepoPath::root();
    let face = Arc::new(Face {
        drive,
        secret,
        closed: AtomicBool::new(false),
        owner: (meta.uid(), meta.gid()),
        names: Mutex::new(Names {
            paths: HashMap::from([(ROOT, root.clone())]),
            ids: HashMap::from([(root, ROOT)]),
            last: ROOT,
        }),
        open: Mutex::default(),
        shown: Mutex::default(),
        lists: Mutex::default(),
    });
    let listener = NFSTcpListener::bind("127.0.0.1:0", Nfs(face.clone())).await?;
    let port = listener.get_listen_port();
    let listening = tokio::spawn(async move { listener.handle_forever().await });
    Ok(Served {
        face,
        port,
        listening,
    })
}

impl Served {
    /// Refuse to be mounted from now on. Call this once it is.
    pub fn close(&self) {
        self.face.closed.store(true, Ordering::Relaxed);
    }

    /// Take no more connections, and let go of the drive. Those there are keep
    /// it until they end.
    pub async fn stop(self) {
        self.listening.abort();
        // It is over either way.
        let _ = self.listening.await;
    }

    /// The file system that is served, as the server sees it.
    #[must_use]
    pub fn files(&self) -> impl NFSFileSystem + 'static + use<> {
        Nfs(self.face.clone())
    }

    /// Let go of the files that nobody has used for `idle`, so that what was
    /// written to them can be taken in: NFS has no close. Call this about every
    /// second, before [`Drive::tick`].
    ///
    /// # Errors
    ///
    /// The local disk failed.
    pub fn settle(&self, idle: Duration) -> Result<(), crate::Error> {
        let idle = |since: &Instant| since.elapsed() >= idle;
        lock(&self.face.lists).retain(|_, (_, used)| !idle(used));
        let mut open = lock(&self.face.open);
        let done: Vec<_> = open
            .iter()
            .filter(|(_, (_, used))| idle(used))
            .map(|(key, (handle, _))| (*key, *handle))
            .collect();
        for (key, handle) in done {
            open.remove(&key);
            self.face.drive.mount.fsync(handle)?;
            self.face.drive.mount.close(handle)?;
        }
        Ok(())
    }
}

type Done<T> = Result<T, nfsstat3>;

fn status(e: &Error) -> nfsstat3 {
    match e {
        Error::NotFound(_) => nfsstat3::NFS3ERR_NOENT,
        Error::Exists(_) => nfsstat3::NFS3ERR_EXIST,
        Error::NotADirectory(_) => nfsstat3::NFS3ERR_NOTDIR,
        Error::IsADirectory(_) => nfsstat3::NFS3ERR_ISDIR,
        Error::NotEmpty(_) => nfsstat3::NFS3ERR_NOTEMPTY,
        Error::Invalid(_) => nfsstat3::NFS3ERR_INVAL,
        Error::Io(e) if e.kind() == io::ErrorKind::StorageFull => nfsstat3::NFS3ERR_NOSPC,
        _ => nfsstat3::NFS3ERR_IO,
    }
}

fn time(time: SystemTime) -> nfstime3 {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    nfstime3 {
        seconds: u32::try_from(since.as_secs()).unwrap_or(u32::MAX),
        nseconds: since.subsec_nanos(),
    }
}

impl Face {
    fn path(&self, id: fileid3) -> Done<RepoPath> {
        let names = lock(&self.names);
        names.paths.get(&id).cloned().ok_or(nfsstat3::NFS3ERR_STALE)
    }

    fn child(&self, dir: fileid3, name: &filename3) -> Done<RepoPath> {
        let dir = self.path(dir)?;
        let name = std::str::from_utf8(name.as_ref()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        match name {
            "." | "" => Ok(dir),
            ".." => Ok(dir.parent().unwrap_or(dir)),
            // A name no volume takes, such as `.git`.
            name => dir.join(name).map_err(|_| nfsstat3::NFS3ERR_ACCES),
        }
    }

    fn wire(&self, id: fileid3, attrs: &Attrs) -> fattr3 {
        let (ftype, mode) = match attrs.kind {
            Kind::File if attrs.executable => (ftype3::NF3REG, 0o700),
            Kind::File => (ftype3::NF3REG, 0o600),
            Kind::Dir => (ftype3::NF3DIR, 0o700),
            Kind::Symlink => (ftype3::NF3LNK, 0o700),
        };
        let time = time(attrs.mtime);
        fattr3 {
            ftype,
            mode,
            nlink: if attrs.kind == Kind::Dir { 2 } else { 1 },
            uid: self.owner.0,
            gid: self.owner.1,
            size: attrs.size,
            used: attrs.size,
            rdev: specdata3::default(),
            fsid: 0,
            fileid: id,
            atime: time,
            mtime: time,
            ctime: time,
        }
    }

    fn attrs(&self, id: fileid3) -> Done<fattr3> {
        let path = self.path(id)?;
        match self.drive.mount.stat(&path) {
            Ok(attrs) => Ok(self.wire(id, &attrs)),
            // It had a number, so it was there once.
            Err(Error::NotFound(_) | Error::NotADirectory(_)) => Err(nfsstat3::NFS3ERR_STALE),
            Err(e) => Err(status(&e)),
        }
    }

    /// Do something that may need the content of the file at `path`.
    fn with_content<T>(&self, path: &RepoPath, work: impl Fn() -> Result<T, Error>) -> Done<T> {
        match self.drive.with_content(path, work) {
            Ok(done) => done.map_err(|e| status(&e)),
            Err(Absent::Coming) => Err(nfsstat3::NFS3ERR_JUKEBOX),
            Err(Absent::Unreachable) => Err(nfsstat3::NFS3ERR_IO),
        }
    }

    /// Use the file `id`, opened for writing or only for reading.
    fn with_open<T>(
        &self,
        id: fileid3,
        write: bool,
        work: impl FnOnce(Handle) -> Result<T, Error>,
    ) -> Done<T> {
        self.look_again();
        // One that is being written is read through the same handle.
        let mut open = lock(&self.open);
        let key = (id, write || open.contains_key(&(id, true)));
        if let Some((handle, used)) = open.get_mut(&key) {
            *used = Instant::now();
            let handle = *handle;
            // Held, so that nobody closes it under this.
            return work(handle).map_err(|e| status(&e));
        }
        drop(open);
        let path = self.path(id)?;
        let how = OpenFlags {
            read: true,
            write,
            ..OpenFlags::default()
        };
        let handle = self.with_content(&path, || self.drive.mount.open_file(&path, how))?;
        if write {
            self.close(id, false);
        } else {
            self.drive.was_read(&path);
        }
        let open = self.keep(id, write, handle)?;
        let done = work(handle).map_err(|e| status(&e));
        drop(open);
        done
    }

    /// Keep `handle` open for the next use of the file `id`. Nobody can close it
    /// while the answer is held.
    fn keep(&self, id: fileid3, write: bool, handle: Handle) -> Done<MutexGuard<'_, OpenFiles>> {
        let mut open = lock(&self.open);
        if let Some((other, _)) = open.insert((id, write), (handle, Instant::now())) {
            // Somebody else was as quick. Both are the same file.
            let _ = self.drive.mount.close(other);
        }
        if open.len() > OPEN {
            let oldest = open.iter().min_by_key(|(_, (_, used))| *used);
            let oldest = oldest.map(|(key, _)| *key);
            if let Some((handle, _)) = oldest.and_then(|key| open.remove(&key)) {
                let closed = self.drive.mount.fsync(handle);
                let closed = closed.and_then(|()| self.drive.mount.close(handle));
                closed.map_err(|e| status(&e))?;
            }
        }
        Ok(open)
    }

    /// Once another trunk is shown, what was open for reading is an old version,
    /// and would not match the size that is reported.
    fn look_again(&self) {
        let now = self.drive.shown.load(Ordering::Relaxed);
        let mut shown = lock(&self.shown);
        if *shown != now {
            *shown = now;
            let readers = |(key, _): &(&(fileid3, bool), _)| !key.1;
            let open: Vec<_> = lock(&self.open)
                .iter()
                .filter(readers)
                .map(|(k, _)| k.0)
                .collect();
            for id in open {
                self.close(id, false);
            }
        }
    }

    fn close(&self, id: fileid3, write: bool) {
        if let Some((handle, _)) = lock(&self.open).remove(&(id, write)) {
            // It fails only for a handle that is closed already.
            let _ = self.drive.mount.close(handle);
        }
    }

    fn set(&self, id: fileid3, attr: &sattr3) -> Done<fattr3> {
        let path = self.path(id)?;
        let wanted = SetAttrs {
            size: match attr.size {
                set_size3::size(size) => Some(size),
                set_size3::Void => None,
            },
            mtime: match attr.mtime {
                set_mtime::DONT_CHANGE => None,
                set_mtime::SET_TO_SERVER_TIME => Some(SystemTime::now()),
                set_mtime::SET_TO_CLIENT_TIME(t) => {
                    Some(UNIX_EPOCH + Duration::new(t.seconds.into(), t.nseconds))
                }
            },
            executable: match attr.mode {
                set_mode3::mode(mode) => Some(mode & 0o100 != 0),
                set_mode3::Void => None,
            },
        };
        if wanted != SetAttrs::default() {
            self.with_content(&path, || self.drive.mount.set_attrs(&path, wanted))?;
            // It may be another file now than the one that was opened.
            self.close(id, false);
        }
        self.attrs(id)
    }

    fn make(
        &self,
        dir: fileid3,
        name: &filename3,
        exclusive: bool,
        truncate: bool,
    ) -> Done<fileid3> {
        let path = self.child(dir, name)?;
        let how = OpenFlags {
            read: true,
            write: true,
            create: true,
            exclusive,
            truncate,
            ..OpenFlags::default()
        };
        let handle = self.with_content(&path, || self.drive.mount.open_file(&path, how))?;
        let id = lock(&self.names).id(&path);
        self.close(id, false);
        drop(self.keep(id, true, handle)?);
        Ok(id)
    }

    /// The listing of `dir`, from its start or the one that is under way.
    fn rows(&self, dir: fileid3, start: bool) -> Done<Rows> {
        if !start && let Some((rows, used)) = lock(&self.lists).get_mut(&dir) {
            *used = Instant::now();
            return Ok(rows.clone());
        }
        let path = self.path(dir)?;
        let listed = self.drive.mount.read_dir(&path);
        let mut names = lock(&self.names);
        let rows: Vec<Row> = listed
            .map_err(|e| status(&e))?
            .into_iter()
            .filter_map(|entry| {
                let id = names.id(&path.join(&entry.name).ok()?);
                Some(Row {
                    id,
                    name: entry.name,
                    attrs: entry.attrs,
                })
            })
            .collect();
        drop(names);
        let rows = Arc::new(rows);
        lock(&self.lists).insert(dir, (rows.clone(), Instant::now()));
        Ok(rows)
    }
}

/// The face as the NFS server takes it. Everything that may wait for a disk or a
/// network runs on a thread of its own.
struct Nfs(Arc<Face>);

impl Nfs {
    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Face) -> Done<T> + Send + 'static,
    ) -> Done<T> {
        let face = self.0.clone();
        let done = tokio::task::spawn_blocking(move || work(&face)).await;
        done.unwrap_or(Err(nfsstat3::NFS3ERR_SERVERFAULT))
    }
}

#[async_trait]
impl NFSFileSystem for Nfs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    fn root_dir(&self) -> fileid3 {
        ROOT
    }

    /// Only a request to mount asks this.
    async fn path_to_id(&self, _: &[u8]) -> Done<fileid3> {
        if self.0.closed.load(Ordering::Relaxed) {
            return Err(nfsstat3::NFS3ERR_ACCES);
        }
        Ok(ROOT)
    }

    fn id_to_fh(&self, id: fileid3) -> nfs_fh3 {
        let mut data = self.0.secret.to_vec();
        data.extend(id.to_le_bytes());
        nfs_fh3 { data }
    }

    fn fh_to_id(&self, handle: &nfs_fh3) -> Done<fileid3> {
        let id = handle.data.strip_prefix(&self.0.secret);
        let id = id.and_then(|id| id.try_into().ok());
        // One from before a restart is no longer good.
        id.map(fileid3::from_le_bytes)
            .ok_or(nfsstat3::NFS3ERR_STALE)
    }

    async fn lookup(&self, dir: fileid3, name: &filename3) -> Done<fileid3> {
        let path = self.0.child(dir, name)?;
        self.run(move |face| {
            face.drive.mount.stat(&path).map_err(|e| status(&e))?;
            Ok(lock(&face.names).id(&path))
        })
        .await
    }

    async fn getattr(&self, id: fileid3) -> Done<fattr3> {
        self.run(move |face| face.attrs(id)).await
    }

    async fn setattr(&self, id: fileid3, attr: sattr3) -> Done<fattr3> {
        self.run(move |face| face.set(id, &attr)).await
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Done<(Vec<u8>, bool)> {
        self.run(move |face| {
            let data = face.with_open(id, false, |handle| {
                face.drive.mount.read(handle, offset, count as usize)
            })?;
            let end =
                data.len() < count as usize || offset + data.len() as u64 >= face.attrs(id)?.size;
            Ok((data, end))
        })
        .await
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Done<fattr3> {
        Ok(self.write_stable(id, offset, data, false).await?.0)
    }

    async fn write_stable(
        &self,
        id: fileid3,
        offset: u64,
        data: &[u8],
        stable: bool,
    ) -> Done<(fattr3, bool)> {
        let data = data.to_vec();
        self.run(move |face| {
            face.with_open(id, true, |handle| {
                face.drive.mount.write(handle, offset, &data)?;
                if stable {
                    face.drive.mount.fsync(handle)?;
                }
                Ok(())
            })?;
            Ok((face.attrs(id)?, stable))
        })
        .await
    }

    async fn commit(&self, id: fileid3, _: u64, _: u32) -> Done<()> {
        self.run(move |face| match lock(&face.open).get(&(id, true)) {
            Some((handle, _)) => face.drive.mount.fsync(*handle).map_err(|e| status(&e)),
            // Closed since, which makes sure of the disk too.
            None => Ok(()),
        })
        .await
    }

    async fn create(
        &self,
        dir: fileid3,
        name: &filename3,
        attr: sattr3,
    ) -> Done<(fileid3, fattr3)> {
        let name = filename3::from(name.as_ref());
        self.run(move |face| {
            let truncate = matches!(attr.size, set_size3::size(0));
            let id = face.make(dir, &name, false, truncate)?;
            Ok((id, face.set(id, &attr)?))
        })
        .await
    }

    async fn create_exclusive(&self, dir: fileid3, name: &filename3) -> Done<fileid3> {
        let name = filename3::from(name.as_ref());
        self.run(move |face| face.make(dir, &name, true, false))
            .await
    }

    async fn mkdir(&self, dir: fileid3, name: &filename3) -> Done<(fileid3, fattr3)> {
        let path = self.0.child(dir, name)?;
        self.run(move |face| {
            face.drive.mount.mkdir(&path).map_err(|e| status(&e))?;
            let id = lock(&face.names).id(&path);
            Ok((id, face.attrs(id)?))
        })
        .await
    }

    async fn remove(&self, dir: fileid3, name: &filename3) -> Done<()> {
        let path = self.0.child(dir, name)?;
        self.run(move |face| {
            let mount = &face.drive.mount;
            let kind = mount.stat(&path).map_err(|e| status(&e))?.kind;
            if kind == Kind::Dir {
                mount.rmdir(&path).map_err(|e| status(&e))?;
            } else {
                mount.remove(&path).map_err(|e| status(&e))?;
            }
            let id = lock(&face.names).forget(&path);
            if let Some(id) = id {
                face.close(id, true);
                face.close(id, false);
            }
            Ok(())
        })
        .await
    }

    async fn rename(
        &self,
        from_dir: fileid3,
        from: &filename3,
        to_dir: fileid3,
        to: &filename3,
    ) -> Done<()> {
        let (from, to) = (self.0.child(from_dir, from)?, self.0.child(to_dir, to)?);
        self.run(move |face| {
            let mount = &face.drive.mount;
            // An empty directory may be replaced by another.
            if from != to
                && mount.stat(&to).is_ok_and(|to| to.kind == Kind::Dir)
                && mount.stat(&from).is_ok_and(|from| from.kind == Kind::Dir)
            {
                mount.rmdir(&to).map_err(|e| status(&e))?;
            }
            face.with_content(&from, || mount.rename(&from, &to))?;
            if from != to {
                let replaced = lock(&face.names).ids.get(&to).copied();
                if let Some(id) = replaced {
                    face.close(id, true);
                    face.close(id, false);
                }
                lock(&face.names).moved(&from, &to);
            }
            Ok(())
        })
        .await
    }

    async fn readdir(&self, dir: fileid3, after: fileid3, most: usize) -> Done<ReadDirResult> {
        self.run(move |face| {
            let rows = face.rows(dir, after == 0)?;
            // A cookie is a place in the listing, counted from one.
            let first = usize::try_from(after).unwrap_or(usize::MAX).min(rows.len());
            let some = rows[first..].iter().take(most).enumerate();
            let entries = some.map(|(at, row)| DirEntry {
                fileid: row.id,
                cookie: (first + at + 1) as u64,
                name: filename3::from(row.name.as_bytes()),
                attr: face.wire(row.id, &row.attrs),
            });
            Ok(ReadDirResult {
                entries: entries.collect(),
                end: first + most >= rows.len(),
            })
        })
        .await
    }

    async fn symlink(
        &self,
        dir: fileid3,
        name: &filename3,
        target: &nfspath3,
        _: &sattr3,
    ) -> Done<(fileid3, fattr3)> {
        let path = self.0.child(dir, name)?;
        let target = String::from_utf8(target.to_vec()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        self.run(move |face| {
            let made = face.drive.mount.symlink(&path, &target);
            made.map_err(|e| status(&e))?;
            let id = lock(&face.names).id(&path);
            Ok((id, face.attrs(id)?))
        })
        .await
    }

    async fn readlink(&self, id: fileid3) -> Done<nfspath3> {
        self.run(move |face| {
            let target = face.drive.mount.read_link(&face.path(id)?);
            Ok(nfspath3::from(target.map_err(|e| status(&e))?.as_bytes()))
        })
        .await
    }

    async fn link(&self, _: fileid3, _: fileid3, _: &filename3) -> Done<fattr3> {
        // A volume has no second names for a file.
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }
}
