//! What the tests share: a key source double, a server on loopback, a client.

use nessie_repo::{LandOutcome, Repo, RepoPath, WorkspaceId};
use nessie_repo_mem::MemRepo;
use nessie_sshd::{Config, Error, Flusher, KeySource, Role, Server, Volume};
use russh::client::{self, AuthResult, Handle};
use russh::keys::{
    Algorithm, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate,
};
use russh_sftp::client::SftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::protocol::StatusCode;
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// A hang guard: how long a test waits for something that should happen at
/// once. Nothing is timed with it.
pub const HANG_GUARD: Duration = Duration::from_secs(30);

/// A key source that answers from a map, counts its calls, and can be told
/// to fail.
#[derive(Default)]
pub struct Keys {
    state: Mutex<KeysState>,
}

#[derive(Default)]
struct KeysState {
    keys: HashMap<String, Vec<String>>,
    calls: usize,
    failing: bool,
}

impl Keys {
    /// Add `key` to the keys the source lists for `login`.
    pub fn add(&self, login: &str, key: &PrivateKey) {
        let line = key.public_key().to_openssh().expect("a key line");
        let mut state = self.state.lock().expect("lock");
        state.keys.entry(login.to_owned()).or_default().push(line);
    }

    pub fn fail(&self, failing: bool) {
        self.state.lock().expect("lock").failing = failing;
    }

    pub fn calls(&self) -> usize {
        self.state.lock().expect("lock").calls
    }
}

impl KeySource for Keys {
    fn keys(&self, login: &str) -> Result<String, Error> {
        let mut state = self.state.lock().expect("lock");
        state.calls += 1;
        if state.failing {
            return Err(Error::KeySource("the test source is down".into()));
        }
        Ok(state
            .keys
            .get(login)
            .map_or(String::new(), |keys| keys.join("\n")))
    }
}

pub fn new_key() -> PrivateKey {
    PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("a key")
}

/// A key source that lists a fresh key for each login, and the keys by login.
pub fn keys_for(logins: &[&str]) -> (Arc<Keys>, HashMap<String, PrivateKey>) {
    let source = Arc::new(Keys::default());
    let mut keys = HashMap::new();
    for login in logins {
        let key = new_key();
        source.add(login, &key);
        keys.insert((*login).to_owned(), key);
    }
    (source, keys)
}

/// The changes the server reported as finished, in order.
pub type Finished = UnboundedReceiver<WorkspaceId>;

/// A volume over `repo` where every login in `access` has the role beside it.
pub fn volume(
    name: &str,
    repo: &Arc<MemRepo>,
    access: &[(&str, Role)],
    finished: &UnboundedSender<WorkspaceId>,
) -> Volume {
    let finished = finished.clone();
    Volume {
        name: name.to_owned(),
        repo: repo.clone(),
        access: access
            .iter()
            .map(|(login, role)| ((*login).to_owned(), *role))
            .collect::<BTreeMap<_, _>>(),
        finished: Arc::new(move |workspace| {
            // The receiver is gone when a test has seen all it waits for.
            let _ = finished.send(workspace.clone());
        }),
    }
}

/// A server that finishes a change at the first tick after the last write.
pub fn config(data_dir: &Path, allow: &[&str]) -> Config {
    let mut config = Config::new(
        "127.0.0.1:0".parse().expect("an address"),
        data_dir.to_owned(),
    );
    config.allow = allow.iter().map(|login| (*login).to_owned()).collect();
    config.quiet = Duration::ZERO;
    config.tick = Duration::from_millis(20);
    config
}

/// A running server.
pub struct Running {
    pub addr: std::net::SocketAddr,
    /// What a merge loop calls before it rebases a workspace.
    pub flush: Flusher,
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<(), Error>>,
}

impl Running {
    pub async fn start(config: Config, volumes: Vec<Volume>, keys: Arc<Keys>) -> Self {
        let server = Server::bind(config, volumes, keys).await.expect("bind");
        let (addr, flush) = (server.local_addr(), server.flusher());
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));
        Self {
            addr,
            flush,
            stop,
            task,
        }
    }

    /// Shut the server down and wait until it has.
    pub async fn stop(self) {
        let _ = self.stop.send(());
        tokio::time::timeout(HANG_GUARD, self.task)
            .await
            .expect("the server shuts down")
            .expect("the server task")
            .expect("a clean shutdown");
    }
}

/// One volume `vol` over a fresh repository, every login a writer, running.
pub struct Fixture {
    pub dir: tempfile::TempDir,
    pub repo: Arc<MemRepo>,
    pub source: Arc<Keys>,
    pub keys: HashMap<String, PrivateKey>,
    pub finished: Finished,
    pub server: Running,
}

impl Fixture {
    pub async fn start(logins: &[&str]) -> Self {
        Self::start_quiet(logins, Duration::ZERO).await
    }

    /// As [`start`](Self::start), with a change finished only `quiet` after
    /// the last write.
    pub async fn start_quiet(logins: &[&str], quiet: Duration) -> Self {
        let dir = tempfile::tempdir().expect("a directory");
        let repo = Arc::new(MemRepo::new());
        let (source, keys) = keys_for(logins);
        let (sender, finished) = unbounded_channel();
        let access: Vec<_> = logins.iter().map(|login| (*login, Role::Write)).collect();
        let mut config = config(dir.path(), logins);
        config.quiet = quiet;
        let server = Running::start(
            config,
            vec![volume("vol", &repo, &access, &sender)],
            source.clone(),
        )
        .await;
        Self {
            dir,
            repo,
            source,
            keys,
            finished,
            server,
        }
    }

    pub async fn sftp(&self, login: &str) -> SftpSession {
        let mut ssh = login_as(self.server.addr, login, &self.keys[login])
            .await
            .expect("the login is accepted");
        sftp(&mut ssh).await
    }
}

/// The client side of a connection. It accepts any host key and remembers it.
pub struct Client {
    host_key: Arc<Mutex<Option<PublicKey>>>,
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, russh::Error> {
        if let PublicKeyOrCertificate::PublicKey { key, .. } = key {
            *self.host_key.lock().expect("lock") = Some(key.clone());
        }
        Ok(true)
    }
}

/// Connect without logging in. Also returns the host key the server showed.
pub async fn connect(addr: std::net::SocketAddr) -> (Handle<Client>, PublicKey) {
    let host_key = Arc::new(Mutex::new(None));
    let client = Client {
        host_key: host_key.clone(),
    };
    let ssh = client::connect(Arc::new(client::Config::default()), addr, client)
        .await
        .expect("connect");
    let seen = host_key.lock().expect("lock").clone().expect("a host key");
    (ssh, seen)
}

pub async fn try_key(ssh: &mut Handle<Client>, login: &str, key: &PrivateKey) -> AuthResult {
    let key = PrivateKeyWithHashAlg::new(Arc::new(key.clone()), None);
    ssh.authenticate_publickey(login, key)
        .await
        .expect("an answer")
}

/// Connect and log in. `None` when the server refuses the login.
pub async fn login_as(
    addr: std::net::SocketAddr,
    login: &str,
    key: &PrivateKey,
) -> Option<Handle<Client>> {
    let (mut ssh, _) = connect(addr).await;
    try_key(&mut ssh, login, key).await.success().then_some(ssh)
}

/// Start the SFTP subsystem on a new channel.
pub async fn sftp(ssh: &mut Handle<Client>) -> SftpSession {
    let channel = ssh.channel_open_session().await.expect("a channel");
    channel
        .request_subsystem(true, "sftp")
        .await
        .expect("the request");
    SftpSession::new(channel.into_stream())
        .await
        .expect("an sftp session")
}

/// The names in a directory, sorted.
pub async fn names(sftp: &SftpSession, dir: &str) -> Vec<String> {
    let mut names: Vec<String> = sftp
        .read_dir(dir)
        .await
        .expect("a listing")
        .map(|entry| entry.file_name().to_string())
        .collect();
    names.sort();
    names
}

/// The status code a refused request came back with.
pub fn code<T>(result: Result<T, SftpError>) -> StatusCode {
    match result {
        Err(SftpError::Status(status)) => status.status_code,
        Err(other) => panic!("expected a status, got {other:?}"),
        Ok(_) => panic!("expected a status, and the request was accepted"),
    }
}

pub fn workspace(login: &str) -> WorkspaceId {
    WorkspaceId::new(login, "default").expect("a workspace id")
}

/// What the repository holds at `path` in a workspace's working copy.
pub fn committed(repo: &MemRepo, workspace: &WorkspaceId, path: &str) -> Option<Vec<u8>> {
    let path: RepoPath = path.parse().expect("a path");
    let mut content = Vec::new();
    repo.read(workspace, &path)
        .ok()?
        .read_to_end(&mut content)
        .ok()?;
    Some(content)
}

/// Wait until the server has finished a change in `login`'s workspace that
/// holds `content` at `path`: the repository has it and it is pending.
pub async fn finished_with(
    finished: &mut Finished,
    repo: &MemRepo,
    login: &str,
    path: &str,
    content: &[u8],
) {
    let id = workspace(login);
    let done = || {
        committed(repo, &id, path).as_deref() == Some(content)
            && repo.open_workspace(&id).is_ok_and(|w| w.pending.is_some())
    };
    while !done() {
        tokio::time::timeout(HANG_GUARD, finished.recv())
            .await
            .unwrap_or_else(|_| panic!("{login}'s change to {path} was never finished"))
            .expect("the server is running");
    }
}

/// What a merge loop does for one workspace: rebase it, then land it.
pub fn land(repo: &MemRepo, login: &str) -> LandOutcome {
    let id = workspace(login);
    repo.rebase(&id).expect("a rebase");
    let trunk = repo.trunk().expect("the trunk");
    repo.land(&id, &trunk).expect("a land")
}

/// A TCP relay in front of `to`, for one connection. Aborting the returned
/// task cuts the connection the way a network does: both sockets close, and
/// neither side gets to say goodbye.
pub async fn relay(to: std::net::SocketAddr) -> (std::net::SocketAddr, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("an address");
    let task = tokio::spawn(async move {
        let (mut near, _) = listener.accept().await.expect("a connection");
        let mut far = tokio::net::TcpStream::connect(to)
            .await
            .expect("the server");
        let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
    });
    (addr, task)
}
