//! Wiring the versioned volumes and the SSH face that serves them.
//!
//! Each `[[volume]]` is one directory under `data_dir/volumes`, holding a
//! git-backed history. It gets one merge loop on a thread of its own, which is
//! the only thing that moves the volume's trunk. The `[sshd]` face serves every
//! volume over SFTP and wakes a volume's merge loop when a workspace finishes a
//! change. A timer wakes every loop for maintenance.
//!
//! [`plan`] checks the configuration and refuses what this version does not
//! serve, by name, before anything is opened. [`start`] opens the volumes and
//! binds the port.

use crate::config::{Config, VolumeConfig};
use anyhow::Context as _;
use nessie_merge::{Land, Report, Wake};
use nessie_repo::Repo;
use nessie_repo_jj::{JjConfig, JjRepo};
use nessie_sshd::{Flusher, GitHubKeys, Role, Server, Volume};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, spawn_blocking};

/// One volume of a [`Plan`].
struct PlannedVolume {
    name: String,
    dir: PathBuf,
    trunk: String,
    access: BTreeMap<String, Role>,
}

/// What `[sshd]` and the `[[volume]]` tables ask for, checked.
pub struct Plan {
    /// The SSH face's settings. Public so a test can shorten the tick.
    pub sshd: nessie_sshd::Config,
    keys_url: String,
    maintain: Duration,
    volumes: Vec<PlannedVolume>,
}

/// Refuse a value this version does not serve, naming the key and the value.
fn only(volume: &str, key: &str, value: &str, served: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        value == served,
        "[[volume]] {volume}: {key} = {value:?} is not implemented yet: only {served:?} is"
    );
    Ok(())
}

fn plan_volume(cfg: &Config, volume: &VolumeConfig) -> anyhow::Result<PlannedVolume> {
    let name = &volume.name;
    only(name, "kind", &volume.kind, "repo")?;
    only(name, "backend", &volume.backend, "git")?;
    only(name, "commit", &volume.commit, "auto")?;
    only(name, "mode", &volume.mode, "normal")?;
    let land: Land = volume
        .land
        .parse()
        .with_context(|| format!("[[volume]] {name}: land"))?;
    land.ensure_implemented()
        .with_context(|| format!("[[volume]] {name}"))?;
    anyhow::ensure!(
        volume.bridge.is_none(),
        "[[volume]] {name}: bridge is not implemented yet: remove it"
    );
    let mut access = BTreeMap::new();
    for (login, role) in &volume.access {
        let role = role.as_str().with_context(|| {
            format!("[[volume]] {name}: access for {login:?} must be a role name: per-login tables are not implemented yet")
        })?;
        let role: Role = role
            .parse()
            .with_context(|| format!("[[volume]] {name}: access for {login:?}"))?;
        access.insert(login.clone(), role);
    }
    Ok(PlannedVolume {
        name: name.clone(),
        dir: cfg.volume_dir(name),
        trunk: volume.trunk.clone(),
        access,
    })
}

/// Check `[sshd]` and the `[[volume]]` tables. `None` when the configuration
/// asks for neither.
///
/// # Errors
///
/// A volume with no enabled `[sshd]` to serve it, a volume listed twice, and
/// every setting this version does not implement, each named.
pub fn plan(cfg: &Config) -> anyhow::Result<Option<Plan>> {
    let Some(sshd) = cfg.sshd.as_ref().filter(|s| s.enabled) else {
        anyhow::ensure!(
            cfg.volumes.is_empty(),
            "[[volume]] tables need an enabled [sshd]: nothing else serves a volume"
        );
        return Ok(None);
    };
    let mut names = BTreeSet::new();
    let mut volumes = Vec::new();
    for volume in &cfg.volumes {
        anyhow::ensure!(
            names.insert(&volume.name),
            "[[volume]] {} is listed twice",
            volume.name
        );
        volumes.push(plan_volume(cfg, volume)?);
    }
    anyhow::ensure!(sshd.maintain_secs > 0, "[sshd] maintain_secs must not be 0");
    let mut face = nessie_sshd::Config::new(sshd.listen, cfg.sshd_dir());
    face.allow.clone_from(&sshd.allow);
    face.quiet = Duration::from_secs(sshd.quiet_secs);
    Ok(Some(Plan {
        sshd: face,
        keys_url: sshd.keys_url.clone(),
        maintain: Duration::from_secs(sshd.maintain_secs),
        volumes,
    }))
}

/// The running SSH face and the volumes behind it.
pub struct Started {
    /// The address the SSH server bound.
    pub addr: SocketAddr,
    stop: oneshot::Sender<()>,
    server: JoinHandle<Result<(), nessie_sshd::Error>>,
    maintenance: JoinHandle<()>,
    merging: Vec<std::thread::JoinHandle<()>>,
}

impl Started {
    /// Shut the face down and wait until every volume is closed, so the same
    /// directories can be opened again. A volume must never have two writers.
    ///
    /// # Errors
    ///
    /// Whatever the SSH server failed with.
    pub async fn stop(self) -> anyhow::Result<()> {
        // The receiver is gone only if the server has already stopped.
        let _ = self.stop.send(());
        let served = self.server.await.context("the SSH server task")?;
        self.maintenance.abort();
        // Wait for the abort, so the timer's senders are dropped and the
        // merge loops can end. It reports only that it was cancelled.
        drop(self.maintenance.await);
        // The server and the timer held the last senders, so every merge loop
        // ends now and drops its volume.
        let merging = self.merging;
        spawn_blocking(move || {
            for thread in merging {
                // A panic in a merge loop was already logged by the panic hook.
                drop(thread.join());
            }
        })
        .await
        .context("waiting for the merge loops")?;
        served.context("the SSH server")
    }
}

fn open_volume(volume: &PlannedVolume) -> anyhow::Result<Arc<JjRepo>> {
    let config = JjConfig {
        trunk: volume.trunk.clone(),
        ..JjConfig::default()
    };
    let repo = if volume.dir.join("jj").exists() {
        JjRepo::open(&volume.dir, config)
    } else {
        std::fs::create_dir_all(&volume.dir)
            .with_context(|| format!("creating {}", volume.dir.display()))?;
        JjRepo::init(&volume.dir, config)
    };
    let repo =
        repo.with_context(|| format!("volume {} at {}", volume.name, volume.dir.display()))?;
    Ok(Arc::new(repo))
}

fn log_report(volume: &str, report: &Report) {
    for landing in &report.landed {
        tracing::info!(volume, workspace = %landing.workspace, trunk = %landing.trunk, "a change landed");
    }
    for reconciled in &report.reconciled {
        for (path, verdict) in &reconciled.verdicts {
            tracing::info!(volume, workspace = %reconciled.workspace, %path, ?verdict, "a conflict was reconciled");
        }
    }
    for workspace in &report.conflicted {
        tracing::warn!(volume, %workspace, "a change is conflicted and waits for its owner");
    }
}

/// A volume that is open, with the two ends of its merge loop's wake-ups.
struct Opened {
    volume: Volume,
    wake: Sender<Wake>,
    woken: Receiver<Wake>,
}

/// Open one volume. Its merge loop starts once the SSH face is bound.
fn open(planned: PlannedVolume) -> anyhow::Result<Opened> {
    let repo = open_volume(&planned)?;
    let (wake, woken) = mpsc::channel();
    // Land whatever was finished before the last shutdown.
    drop(wake.send(Wake::Changed));
    let finished = wake.clone();
    let volume = Volume {
        name: planned.name,
        repo: repo as Arc<dyn Repo>,
        access: planned.access,
        // The loop is gone only at shutdown, when nothing is left to wake.
        finished: Arc::new(move |workspace| drop(finished.send(Wake::Finished(workspace.clone())))),
    };
    Ok(Opened {
        volume,
        wake,
        woken,
    })
}

/// Start a volume's merge loop on a thread of its own. Before the loop
/// rebases a workspace it has `flush` put that workspace's saves into the
/// repository, so a save made before the trunk moved is rebased with it.
fn merge(
    name: String,
    repo: Arc<dyn Repo>,
    woken: Receiver<Wake>,
    flush: Flusher,
) -> anyhow::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(format!("nessie-merge-{name}"))
        .spawn(move || {
            nessie_merge::run(
                &*repo,
                &woken,
                |workspace| flush(&name, workspace),
                |report| log_report(&name, report),
            );
        })
        .context("starting a merge loop")
}

/// Open every volume, start its merge loop, and bind the SSH face.
///
/// # Errors
///
/// A volume that cannot be opened or created, or a port that cannot be bound.
/// Either stops startup: a daemon that silently serves fewer volumes than its
/// configuration lists is worse than one that does not start.
pub async fn start(plan: Plan) -> anyhow::Result<Started> {
    let Plan {
        sshd,
        keys_url,
        maintain,
        volumes,
    } = plan;
    let opened = spawn_blocking(move || {
        volumes
            .into_iter()
            .map(open)
            .collect::<anyhow::Result<Vec<_>>>()
    })
    .await
    .context("opening the volumes")??;
    let (mut served, mut wakes, mut loops) = (Vec::new(), Vec::new(), Vec::new());
    for Opened {
        volume,
        wake,
        woken,
    } in opened
    {
        tracing::info!(volume = %volume.name, logins = volume.access.len(), "volume open");
        loops.push((volume.name.clone(), volume.repo.clone(), woken));
        served.push(volume);
        wakes.push(wake);
    }

    let keys = Arc::new(GitHubKeys::with_base(keys_url));
    let server = Server::bind(sshd, served, keys).await.context("[sshd]")?;
    let mut merging = Vec::new();
    for (name, repo, woken) in loops {
        merging.push(merge(name, repo, woken, server.flusher())?);
    }
    let addr = server.local_addr();
    tracing::info!(%addr, "SSH face listening (SFTP only)");
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(server.run(async {
        // An error means the sender was dropped, which is also a reason to stop.
        drop(stopped.await);
    }));
    let maintenance = tokio::spawn(async move {
        let mut every = tokio::time::interval(maintain);
        every.tick().await; // the first tick is immediate, and a fresh start has nothing to prune
        loop {
            every.tick().await;
            for wake in &wakes {
                drop(wake.send(Wake::Maintain));
            }
        }
    });
    Ok(Started {
        addr,
        stop,
        server,
        maintenance,
        merging,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml: &str) -> Config {
        toml::from_str(toml).expect("the test configuration parses")
    }

    fn refusal(toml: &str) -> String {
        match plan(&parse(toml)) {
            Ok(_) => panic!("this configuration should be refused:\n{toml}"),
            Err(e) => format!("{e:#}"),
        }
    }

    const SSHD: &str = "[sshd]\nallow = [\"alice\"]\n";

    #[test]
    fn no_tables_plan_nothing() {
        assert!(plan(&Config::default()).expect("plan").is_none());
        let off = parse("[sshd]\nenabled = false\n");
        assert!(plan(&off).expect("plan").is_none());
    }

    #[test]
    fn a_design_shaped_volume_plans_with_its_defaults() {
        let cfg = parse(&format!(
            "data_dir = \"/d\"\n{SSHD}quiet_secs = 7\n[[volume]]\nname = \"notes\"\n[volume.access]\nalice = \"admin\"\nbob = \"read\"\n"
        ));
        let plan = plan(&cfg).expect("plan").expect("a plan");
        assert_eq!(plan.sshd.allow, ["alice"]);
        assert_eq!(plan.sshd.quiet, Duration::from_secs(7));
        assert_eq!(plan.sshd.data_dir, PathBuf::from("/d/sshd"));
        assert_eq!(plan.keys_url, "https://github.com");
        let volume = &plan.volumes[0];
        assert_eq!(
            (volume.name.as_str(), volume.trunk.as_str()),
            ("notes", "main")
        );
        assert_eq!(volume.dir, PathBuf::from("/d/volumes/notes"));
        assert_eq!(volume.access["alice"], Role::Write);
        assert_eq!(volume.access["bob"], Role::Read);
    }

    #[test]
    fn a_volume_needs_an_enabled_sshd() {
        assert!(refusal("[[volume]]\nname = \"notes\"\n").contains("need an enabled [sshd]"));
        let off = "[sshd]\nenabled = false\n[[volume]]\nname = \"notes\"\n";
        assert!(refusal(off).contains("need an enabled [sshd]"));
    }

    #[test]
    fn what_is_not_implemented_is_refused_by_key_and_value() {
        for (line, key, value) in [
            ("land = \"client\"", "land", "client"),
            ("land = \"review\"", "land", "review"),
            ("land = \"sideways\"", "land", "sideways"),
            ("kind = \"messages\"", "kind", "messages"),
            ("backend = \"cas\"", "backend", "cas"),
            ("commit = \"explicit\"", "commit", "explicit"),
            ("mode = \"append-only\"", "mode", "append-only"),
            (
                "bridge = \"git@example.com:a/b.git\"",
                "bridge",
                "not implemented",
            ),
        ] {
            let refused = refusal(&format!("{SSHD}[[volume]]\nname = \"notes\"\n{line}\n"));
            assert!(refused.contains("notes"), "{line}: {refused}");
            assert!(
                refused.contains(key) && refused.contains(value),
                "{line}: {refused}"
            );
        }
    }

    #[test]
    fn access_is_a_role_name_and_nothing_else() {
        let table = format!(
            "{SSHD}[[volume]]\nname = \"notes\"\n[volume.access]\n\"alice/*\" = {{ role = \"write\", land = \"client\" }}\n"
        );
        assert!(refusal(&table).contains("per-login tables are not implemented"));
        let unknown =
            format!("{SSHD}[[volume]]\nname = \"notes\"\n[volume.access]\nalice = \"owner\"\n");
        assert!(refusal(&unknown).contains("alice"));
    }

    #[test]
    fn a_volume_listed_twice_and_an_unknown_key_are_refused() {
        let twice = format!("{SSHD}[[volume]]\nname = \"notes\"\n[[volume]]\nname = \"notes\"\n");
        assert!(refusal(&twice).contains("listed twice"));
        let typo = format!("{SSHD}[[volume]]\nname = \"notes\"\ntrnk = \"main\"\n");
        assert!(
            toml::from_str::<Config>(&typo).is_err(),
            "a misspelt key must not be ignored"
        );
    }
}
