//! The mounts a server holds, one per volume and login, and the ticker that
//! flushes and finishes them.

use crate::{Config, Error, Role, Volume, paths};
use nessie_repo::{Repo, WorkspaceId};
use nessie_tree::Trees;
use nessie_workspace::{Mount, Options};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::oneshot;
use tokio::task::spawn_blocking;
use tokio::time::MissedTickBehavior;
use tracing::error;

/// The name of the one workspace a login has on a volume over SFTP.
pub(crate) const WORKSPACE: &str = "default";

struct Live {
    volume: String,
    workspace: WorkspaceId,
    mount: Arc<Mount>,
}

/// What serves a volume to clients with their own copy.
pub(crate) struct Served {
    pub(crate) repo: Arc<dyn Repo>,
    pub(crate) trees: Arc<Trees>,
    /// See [`Volume::finished`].
    pub(crate) finished: Arc<dyn Fn(&WorkspaceId) + Send + Sync>,
}

/// The volumes of a server and every mount made on them so far.
pub(crate) struct Mounts {
    volumes: BTreeMap<String, Volume>,
    /// One for each volume.
    trees: BTreeMap<String, Arc<Trees>>,
    /// `<data_dir>/spool`.
    spool: PathBuf,
    quiet: Duration,
    /// Keyed by volume and login. A mount is made on first use and kept for
    /// the life of the server: all connections of a login share it, so they
    /// see each other's unflushed writes, and no two mounts ever share a spool.
    live: Mutex<BTreeMap<(String, String), Arc<Live>>>,
}

impl Mounts {
    /// Check the volumes and open their trees. This touches the disk, so it
    /// runs on a blocking thread.
    pub(crate) fn new(config: &Config, volumes: Vec<Volume>) -> Result<Self, Error> {
        let mut by_name = BTreeMap::new();
        for volume in volumes {
            if !paths::is_volume_name(&volume.name) {
                return Err(Error::Config(format!(
                    "{:?} is not a valid volume name",
                    volume.name
                )));
            }
            if let Some(twice) = by_name.insert(volume.name.clone(), volume) {
                return Err(Error::Config(format!(
                    "volume {:?} is listed twice",
                    twice.name
                )));
            }
        }
        let mut trees = BTreeMap::new();
        for name in by_name.keys() {
            let opened = Trees::open(&config.data_dir.join("trees").join(name))?;
            trees.insert(name.clone(), Arc::new(opened));
        }
        Ok(Self {
            volumes: by_name,
            trees,
            spool: config.data_dir.join("spool"),
            quiet: config.quiet,
            live: Mutex::new(BTreeMap::new()),
        })
    }

    /// The role `login` has on `volume`. `None` both for a volume that does
    /// not exist and for one the login has no role on, so the two look alike.
    pub(crate) fn role(&self, volume: &str, login: &str) -> Option<Role> {
        self.volumes.get(volume)?.access.get(login).copied()
    }

    /// What serves `volume` as a tree. This does not look at any role.
    pub(crate) fn served(&self, volume: &str) -> Option<Served> {
        let trees = self.trees.get(volume)?.clone();
        let volume = self.volumes.get(volume)?;
        Some(Served {
            repo: volume.repo.clone(),
            trees,
            finished: volume.finished.clone(),
        })
    }

    /// The names of the volumes `login` has a role on, in order.
    pub(crate) fn visible(&self, login: &str) -> Vec<String> {
        self.volumes
            .values()
            .filter(|volume| volume.access.contains_key(login))
            .map(|volume| volume.name.clone())
            .collect()
    }

    /// The mount of `login`'s workspace on `volume`, made on first use. This
    /// touches the spool and the repository, so it runs on a blocking thread.
    pub(crate) fn mount(
        &self,
        volume: &str,
        login: &str,
    ) -> Result<Arc<Mount>, nessie_workspace::Error> {
        // Held while the mount is made: two connections asking at once must
        // end up with the same mount, never two over one spool.
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (volume.to_owned(), login.to_owned());
        if let Some(found) = live.get(&key) {
            return Ok(found.mount.clone());
        }
        let Some(served) = self.volumes.get(volume) else {
            return Err(nessie_workspace::Error::Invalid(format!(
                "no volume {volume}"
            )));
        };
        let workspace = WorkspaceId::new(login, WORKSPACE)
            .map_err(|e| nessie_workspace::Error::Invalid(e.to_string()))?;
        let mut options = Options::new(SystemTime::now());
        options.quiet = self.quiet;
        let mount = Arc::new(Mount::open(
            served.repo.clone(),
            workspace.clone(),
            self.spool.join(volume).join(login).join(WORKSPACE),
            options,
        )?);
        let made = Live {
            volume: key.0.clone(),
            workspace,
            mount: mount.clone(),
        };
        live.insert(key, Arc::new(made));
        Ok(mount)
    }

    /// Reopen the mount of every spool an earlier run left on disk, so the
    /// ticker finishes what was saved before a restart without waiting for
    /// its login to connect again. A spool whose login may no longer write to
    /// the volume is left where it is. This touches the spools and the
    /// repositories, so it runs on a blocking thread.
    pub(crate) fn recover(&self) {
        for (name, volume) in &self.volumes {
            let Ok(logins) = std::fs::read_dir(self.spool.join(name)) else {
                continue; // nobody has used this volume yet
            };
            for login in logins
                .flatten()
                .filter_map(|l| l.file_name().into_string().ok())
            {
                if volume.access.get(&login) != Some(&Role::Write) {
                    continue;
                }
                if let Err(e) = self.mount(name, &login) {
                    error!(volume = %name, %login, error = %e, "could not reopen a workspace's spool");
                }
            }
        }
    }

    fn all(&self) -> Vec<Arc<Live>> {
        let live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        live.values().cloned().collect()
    }

    /// Tick every mount once, and report each change a tick finished.
    // ponytail: one mount after another, so a slow repository holds up the
    // ticks of the mounts behind it. Tick them side by side if that shows.
    async fn tick(self: &Arc<Self>) {
        for live in self.all() {
            let mounts = self.clone();
            let ticked = spawn_blocking(move || {
                match live.mount.tick(Instant::now()) {
                    Ok(Some(_)) => {
                        if let Some(volume) = mounts.volumes.get(&live.volume) {
                            (volume.finished)(&live.workspace);
                        }
                    }
                    Ok(None) => {}
                    // The mount tries again one quiet period later. Nothing
                    // a client saved is lost, so the ticker carries on.
                    Err(e) => error!(
                        volume = %live.volume, workspace = %live.workspace, error = %e,
                        "could not flush and finish a workspace"
                    ),
                }
            });
            if let Err(e) = ticked.await {
                error!(error = %e, "a tick panicked");
            }
        }
    }

    /// Tick every mount every `every`, until `stop` is sent or dropped. A
    /// tick that has started runs to its end first.
    pub(crate) async fn tick_until(
        self: Arc<Self>,
        every: Duration,
        mut stop: oneshot::Receiver<()>,
    ) {
        let mut interval = tokio::time::interval(every);
        // After a slow tick, wait a full period. A burst of ticks to catch
        // up would only measure the quiet period wrongly.
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = &mut stop => return,
                _ = interval.tick() => self.tick().await,
            }
        }
    }

    /// Flush the mount of one workspace, if it has one. For the merge loop,
    /// just before it rebases the workspace. This blocks.
    pub(crate) fn flush_one(&self, volume: &str, workspace: &WorkspaceId) {
        let key = (volume.to_owned(), workspace.login().to_owned());
        let live = {
            let live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
            live.get(&key).cloned()
        };
        let Some(live) = live.filter(|live| live.workspace == *workspace) else {
            return; // no spool, so nothing is waiting in one
        };
        if let Err(e) = live.mount.flush() {
            // The save stays in the spool and goes with the next flush.
            error!(%volume, %workspace, error = %e, "could not flush a workspace before its rebase");
        }
    }

    /// Flush every mount, so that nothing a client saved is left only in a spool.
    pub(crate) async fn flush(&self) {
        for live in self.all() {
            let flushed = spawn_blocking(move || {
                if let Err(e) = live.mount.flush() {
                    error!(
                        volume = %live.volume, workspace = %live.workspace, error = %e,
                        "could not flush a workspace at shutdown"
                    );
                }
            });
            if let Err(e) = flushed.await {
                error!(error = %e, "a flush panicked");
            }
        }
    }
}
