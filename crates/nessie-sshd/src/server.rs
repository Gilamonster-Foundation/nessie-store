//! The server: binding, the host key, accepting connections, shutting down.

use crate::login::Logins;
use crate::mounts::Mounts;
use crate::session::{Connection, Shared};
use crate::{Config, Error, KeySource, Volume};
use nessie_repo::WorkspaceId;
use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, PrivateKey};
use russh::server::Server as _;
use russh::{MethodKind, MethodSet};
use std::fs;
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::task::spawn_blocking;
use tracing::{info, warn};

/// The name of the host key file in the data directory.
const HOST_KEY: &str = "ssh_host_ed25519_key";

/// The least time a refused login attempt takes, whatever the reason. A
/// refusal that came from the allowlist then looks like one that came after
/// a lookup of the login's keys, as long as the lookup was quicker than this.
const REJECTION_TIME: Duration = Duration::from_secs(1);

/// A client that sends nothing is asked for a sign of life this often, and
/// dropped after [`KEEPALIVE_MAX`] unanswered asks. A file left open by a
/// vanished client is closed with its connection.
const KEEPALIVE: Duration = Duration::from_secs(30);
const KEEPALIVE_MAX: usize = 3;

/// A connection on which nothing at all arrives for this long is closed.
/// Keepalive answers count, so a live but idle client stays connected.
const INACTIVITY: Duration = Duration::from_secs(600);

/// The channels one connection may hold. A client needs one per SFTP session.
const MAX_CHANNELS: usize = 16;

/// A hang guard for shutdown, not a grace period: connections are told to
/// go and normally are gone at once. After this the mounts are flushed
/// anyway, without what a stuck connection still holds open.
const DRAIN_HANG_GUARD: Duration = Duration::from_secs(10);

/// Flushes one workspace's mount. See [`Server::flusher`].
pub type Flusher = Arc<dyn Fn(&str, &WorkspaceId) + Send + Sync>;

/// An SFTP server that is bound and ready to [`run`](Server::run).
pub struct Server {
    listener: TcpListener,
    addr: SocketAddr,
    ssh: Arc<russh::server::Config>,
    shared: Arc<Shared>,
    tick: Duration,
}

/// Load the host key, or make and store one on first start. Every later
/// start must present the same key, or clients refuse to connect.
fn host_key(data_dir: &Path) -> Result<PrivateKey, Error> {
    let path = data_dir.join(HOST_KEY);
    let bad = |e: russh::keys::ssh_key::Error| Error::HostKey(format!("{}: {e}", path.display()));
    if path.exists() {
        return PrivateKey::read_openssh_file(&path).map_err(bad);
    }
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).map_err(bad)?;
    // Written whole and moved into place: a start that died halfway must not
    // leave a cut-off key that every later start fails on. On Unix the file
    // is made with mode 0600.
    let scratch = data_dir.join(format!("{HOST_KEY}.tmp"));
    key.write_openssh_file(&scratch, LineEnding::LF)
        .map_err(bad)?;
    fs::rename(&scratch, &path)?;
    info!(key = %key.public_key().fingerprint(russh::keys::HashAlg::Sha256), "made a host key");
    Ok(key)
}

impl Server {
    /// Prepare the data directory, load or make the host key, and bind
    /// [`Config::listen`]. No connection is accepted before [`run`](Server::run).
    ///
    /// # Errors
    ///
    /// [`Error::Config`] for a zero tick, a volume name that is not valid or
    /// is listed twice. [`Error::Io`] when the data directory or the socket
    /// fails. [`Error::HostKey`] when the host key file is not a private key.
    pub async fn bind(
        config: Config,
        volumes: Vec<Volume>,
        keys: Arc<dyn KeySource>,
    ) -> Result<Self, Error> {
        if config.tick.is_zero() {
            return Err(Error::Config("the tick must not be zero".into()));
        }
        let data_dir = config.data_dir.clone();
        let cache = data_dir.join("keys");
        let settings = config.clone();
        let prepared = spawn_blocking(move || {
            let mounts = Arc::new(Mounts::new(&settings, volumes)?);
            fs::create_dir_all(data_dir.join("keys"))?;
            let key = host_key(&data_dir)?;
            mounts.recover();
            Ok::<_, Error>((key, mounts))
        });
        let (key, mounts) = prepared
            .await
            .map_err(|e| Error::HostKey(format!("preparing it panicked: {e}")))??;

        let mut ssh = russh::server::Config::default();
        ssh.methods = MethodSet::from(&[MethodKind::PublicKey][..]);
        ssh.keys = vec![key];
        ssh.auth_rejection_time = REJECTION_TIME;
        // OpenSSH opens with a "none" request to learn the methods. Nothing
        // was decided there, so there is nothing for a delay to hide.
        ssh.auth_rejection_time_initial = Some(Duration::ZERO);
        ssh.inactivity_timeout = Some(INACTIVITY);
        ssh.keepalive_interval = Some(KEEPALIVE);
        ssh.keepalive_max = KEEPALIVE_MAX;
        ssh.max_channels = MAX_CHANNELS;
        // With Nagle's algorithm on, each small reply waits for the client's
        // delayed ACK, and a copy of many small files takes minutes.
        ssh.nodelay = true;

        let listener = TcpListener::bind(config.listen).await?;
        Ok(Self {
            addr: listener.local_addr()?,
            listener,
            ssh: Arc::new(ssh),
            shared: Arc::new(Shared {
                logins: Logins::new(&config.allow, cache, keys),
                mounts,
                started: SystemTime::now(),
            }),
            tick: config.tick,
        })
    }

    /// A way to flush one workspace's mount: everything its client has saved
    /// goes from the spool into the repository's working copy. The arguments
    /// are the volume's name and the workspace. A workspace nobody has mounted
    /// has no spool, and the call does nothing.
    ///
    /// Give this to the volume's merge loop, to call just before it rebases a
    /// workspace. A save still in the spool at that point would otherwise be
    /// written over whatever the rebase brought in. The call blocks, so it
    /// belongs on a thread that may.
    ///
    /// It holds the server's mounts weakly. A merge loop ends when the last
    /// sender of its wake-ups is dropped, and the mounts own one. Once the
    /// server is gone the call does nothing: a stopped server has flushed.
    #[must_use]
    pub fn flusher(&self) -> Flusher {
        let mounts = Arc::downgrade(&self.shared.mounts);
        Arc::new(move |volume, workspace| {
            if let Some(mounts) = mounts.upgrade() {
                mounts.flush_one(volume, workspace);
            }
        })
    }

    /// The address the server listens on. With port 0 in
    /// [`Config::listen`], this is where the chosen port shows.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Serve until `shutdown` completes.
    ///
    /// One background task ticks every mount each [`Config::tick`]. On
    /// shutdown the server stops accepting, disconnects every client, waits
    /// for their open files to be closed, and flushes every mount, so that
    /// nothing a client saved is left only in a spool.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] when the listening socket fails. The mounts are flushed
    /// before that is returned.
    pub async fn run(self, shutdown: impl Future<Output = ()>) -> Result<(), Error> {
        let Self {
            listener,
            ssh,
            shared,
            tick,
            ..
        } = self;
        let mounts = shared.mounts.clone();
        let (stop, stopped) = oneshot::channel();
        let ticker = tokio::spawn(mounts.clone().tick_until(tick, stopped));

        // Every connection and every SFTP channel holds a clone of `alive`.
        // `gone` yields `None` once the last of them is dropped.
        let (alive, mut gone) = mpsc::channel::<()>(1);
        let mut acceptor = Acceptor { shared, alive };
        let served = {
            let mut running = acceptor.run_on_socket(ssh, &listener);
            let handle = running.handle();
            tokio::pin!(shutdown);
            tokio::select! {
                failed = &mut running => failed,
                () = &mut shutdown => {
                    handle.shutdown("the server is shutting down".to_owned());
                    running.await
                }
            }
        };
        drop(listener);
        drop(acceptor);

        if tokio::time::timeout(DRAIN_HANG_GUARD, gone.recv())
            .await
            .is_err()
        {
            warn!("some connections did not close, shutting down without them");
        }
        // Sent, not just dropped, to make the order plain: the ticker ends
        // its current round, and only then are the mounts flushed.
        let _ = stop.send(());
        if let Err(e) = ticker.await {
            warn!(error = %e, "the ticker panicked");
        }
        mounts.flush().await;
        Ok(served?)
    }
}

/// Makes the handler of each accepted connection.
struct Acceptor {
    shared: Arc<Shared>,
    alive: mpsc::Sender<()>,
}

impl russh::server::Server for Acceptor {
    type Handler = Connection;

    fn new_client(&mut self, peer: Option<SocketAddr>) -> Connection {
        Connection::new(self.shared.clone(), peer, self.alive.clone())
    }
}
