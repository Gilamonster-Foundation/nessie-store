//! The SFTP subsystem of one channel: its open handles, and how a client
//! path becomes a call on one of the login's mounts. The requests themselves
//! are in `requests`.

mod requests;

use crate::mounts::Mounts;
use crate::paths::{self, Place};
use crate::{Role, attrs};
use nessie_repo::RepoPath;
use nessie_workspace::{Error as MountError, Mount};
use russh_sftp::protocol::{Attrs, File, Handle, SftpHandle, SftpString, Status, StatusCode};
use russh_sftp::server::StatusReply;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::mpsc;
use tokio::task::spawn_blocking;
use tracing::{error, warn};

type Reply<T> = Result<T, StatusReply>;

/// The most handles one channel may hold open. Every open file holds a file
/// descriptor of the server.
const MAX_OPEN: usize = 1024;

/// The most bytes one read returns. OpenSSH refuses a reply longer than
/// 256 KiB, and a client asks again for what a short read left out.
const MAX_READ: u32 = 255 * 1024;

/// How many names one `readdir` reply carries, which keeps the reply well
/// under the packet limit.
const NAMES_PER_REPLY: usize = 100;

/// What a request needs from the path it names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Need {
    /// To look at it.
    Look,
    /// To change its content or attributes.
    Change,
    /// To create, remove or rename the name itself.
    Name,
}

/// A client path that leads into a volume the login has a role on.
struct Spot {
    volume: String,
    path: RepoPath,
    role: Role,
}

#[derive(Clone)]
struct OpenFile {
    mount: Arc<Mount>,
    handle: nessie_workspace::Handle,
    /// The mount has no call that takes a handle for `fstat` and `fsetstat`,
    /// so they go by the path the file was opened at.
    path: RepoPath,
    may_change: bool,
}

enum Open {
    File(OpenFile),
    /// The names not sent yet. The listing is read once, at `opendir`.
    Dir(Vec<File>),
}

/// The SFTP handler of one channel.
pub(crate) struct Sftp {
    login: String,
    mounts: Arc<Mounts>,
    /// The modification time `/` reports.
    started: SystemTime,
    /// Keyed by the handle string sent to the client: a number counted up
    /// per channel, so a handle of another channel means nothing here.
    open: HashMap<Vec<u8>, Open>,
    next: u64,
    /// Dropped when the channel is gone and its files are closed. Shutdown
    /// waits for that.
    alive: mpsc::Sender<()>,
}

/// Run a mount call on a blocking thread: a mount does file I/O and waits
/// for the repository, neither of which may hold up the async executor.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, MountError> + Send + 'static,
) -> Reply<T> {
    match spawn_blocking(work).await {
        Ok(done) => done.map_err(attrs::status),
        Err(e) => {
            error!(error = %e, "a request panicked");
            Err(StatusCode::Failure.into())
        }
    }
}

fn denied() -> StatusReply {
    StatusCode::PermissionDenied.into()
}

impl Sftp {
    pub(crate) fn new(
        login: String,
        mounts: Arc<Mounts>,
        started: SystemTime,
        alive: mpsc::Sender<()>,
    ) -> Self {
        Self {
            login,
            mounts,
            started,
            open: HashMap::new(),
            next: 0,
            alive,
        }
    }

    /// Where `raw` leads, if the login may do what `need` says there.
    /// `Ok(None)` is `/`, and only for [`Need::Look`].
    fn locate(&self, raw: &SftpString, need: Need) -> Reply<Option<Spot>> {
        let looking = need == Need::Look;
        let Some(place) = paths::place(raw.as_bytes()) else {
            return Err(if looking {
                StatusCode::NoSuchFile.into()
            } else {
                StatusCode::Failure.with_message("not a valid path")
            });
        };
        let Place::Volume { volume, path } = place else {
            return if looking { Ok(None) } else { Err(denied()) };
        };
        // Volumes are not made, removed or renamed over SFTP. The answer is
        // the same for every name, so it says nothing about which exist.
        if need == Need::Name && path.is_root() {
            return Err(denied());
        }
        match self.mounts.role(&volume, &self.login) {
            None => Err(StatusCode::NoSuchFile.into()),
            Some(Role::Read) if !looking => Err(denied()),
            Some(role) => Ok(Some(Spot { volume, path, role })),
        }
    }

    /// Run `work` on the mount behind `spot`.
    async fn at<T: Send + 'static>(
        &self,
        spot: Spot,
        work: impl FnOnce(&Arc<Mount>, &RepoPath) -> Result<T, MountError> + Send + 'static,
    ) -> Reply<T> {
        let (mounts, login) = (self.mounts.clone(), self.login.clone());
        blocking(move || work(&mounts.mount(&spot.volume, &login)?, &spot.path)).await
    }

    /// Run `work` on the mount behind a client path that must lead into a volume.
    async fn on<T: Send + 'static>(
        &self,
        raw: &SftpString,
        need: Need,
        work: impl FnOnce(&Arc<Mount>, &RepoPath) -> Result<T, MountError> + Send + 'static,
    ) -> Reply<T> {
        match self.locate(raw, need)? {
            Some(spot) => self.at(spot, work).await,
            None => Err(StatusCode::Failure.with_message("/ is a directory")),
        }
    }

    fn room(&self) -> Reply<()> {
        if self.open.len() < MAX_OPEN {
            Ok(())
        } else {
            Err(StatusCode::Failure.with_message("too many open handles"))
        }
    }

    fn keep(&mut self, id: u32, open: Open) -> Handle {
        self.next += 1;
        let name = self.next.to_string().into_bytes();
        self.open.insert(name.clone(), open);
        Handle {
            id,
            handle: name.into(),
        }
    }

    fn file(&self, handle: &SftpHandle) -> Reply<OpenFile> {
        match self.open.get(handle.as_bytes()) {
            Some(Open::File(file)) => Ok(file.clone()),
            _ => Err(StatusCode::Failure.with_message("not an open file")),
        }
    }

    /// `stat` and `lstat` are one call: a link is reported, never followed.
    async fn attrs(&self, id: u32, path: &SftpString) -> Reply<Attrs> {
        let attrs = match self.locate(path, Need::Look)? {
            None => attrs::directory(self.started, &self.login),
            Some(spot) => {
                let login = self.login.clone();
                self.at(spot, move |mount, path| {
                    Ok(attrs::wire(&mount.stat(path)?, &login))
                })
                .await?
            }
        };
        Ok(Attrs { id, attrs })
    }

    /// `rename` and `posix-rename@openssh.com` are one call, and both replace
    /// a file at the target. The draft says plain `rename` fails when the
    /// target exists. A mount has one rename, which replaces, and a client
    /// that saves by renaming a temporary file over the old one wants that
    /// whichever request it sends.
    async fn rename_to(&self, id: u32, old: &SftpString, new: &SftpString) -> Reply<Status> {
        let (Some(from), Some(to)) = (self.locate(old, Need::Name)?, self.locate(new, Need::Name)?)
        else {
            return Err(denied());
        };
        if from.volume != to.volume {
            return Err(StatusCode::Failure.with_message("cannot rename across volumes"));
        }
        self.at(from, move |mount, path| mount.rename(path, &to.path))
            .await?;
        Ok(attrs::ok(id))
    }
}

/// A channel that ends without closing its files (a dropped connection)
/// must not leave them open: a mount never flushes a file that is open for
/// writing.
impl Drop for Sftp {
    fn drop(&mut self) {
        let files: Vec<OpenFile> = self
            .open
            .drain()
            .filter_map(|(_, open)| match open {
                Open::File(file) => Some(file),
                Open::Dir(_) => None,
            })
            .collect();
        if files.is_empty() {
            return;
        }
        let alive = self.alive.clone();
        let close = move || {
            for file in files {
                if let Err(e) = file.mount.close(file.handle) {
                    warn!(path = %file.path, error = %e, "could not close a file of a closed channel");
                }
            }
            drop(alive);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(close);
            }
            // No runtime to hand the work to: closing here is still right.
            Err(_) => close(),
        }
    }
}
