//! The SSH face end to end, as the daemon wires it: a configuration file, a
//! git-backed volume, a merge loop, and a real SSH client.

mod copy;
mod drive;

use nessie_store::config::Config;
use nessie_store::nefs::{self, Started};
use russh::client::{self, Handle};
use russh::keys::{
    Algorithm, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate,
};
use russh_sftp::client::SftpSession;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

/// A hang guard: how long the test waits for something the server does by
/// itself. Nothing is timed with it.
const HANG_GUARD: Duration = Duration::from_secs(120);

/// Answer `GET /<login>.keys` from `keys`, as the key source would.
async fn serve_keys(listener: TcpListener, keys: BTreeMap<String, String>) {
    while let Ok((mut socket, _)) = listener.accept().await {
        let mut request = Vec::new();
        let mut chunk = [0u8; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            match socket.read(&mut chunk).await {
                Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                _ => break,
            }
        }
        let request = String::from_utf8_lossy(&request);
        let login = request
            .strip_prefix("GET /")
            .and_then(|rest| rest.split_once(".keys "))
            .map(|(login, _)| login);
        let (status, body) = match login.and_then(|login| keys.get(login)) {
            Some(keys) => ("200 OK", keys.as_str()),
            None => ("404 Not Found", "Not Found"),
        };
        let reply = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(reply.as_bytes()).await;
    }
}

/// The client side of a connection. It accepts any host key and remembers it.
struct Client {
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

/// Log in and start SFTP. Also returns the host key the server showed.
async fn sftp_as(
    addr: SocketAddr,
    login: &str,
    key: &PrivateKey,
) -> (Handle<Client>, SftpSession, PublicKey) {
    let host_key = Arc::new(Mutex::new(None));
    let handler = Client {
        host_key: host_key.clone(),
    };
    let mut ssh = client::connect(Arc::new(client::Config::default()), addr, handler)
        .await
        .expect("connect");
    let key = PrivateKeyWithHashAlg::new(Arc::new(key.clone()), None);
    let auth = ssh
        .authenticate_publickey(login, key)
        .await
        .expect("an answer");
    assert!(auth.success(), "{login} should be let in");
    let channel = ssh.channel_open_session().await.expect("a channel");
    channel
        .request_subsystem(true, "sftp")
        .await
        .expect("the request");
    let sftp = SftpSession::new(channel.into_stream())
        .await
        .expect("an sftp session");
    let seen = host_key.lock().expect("lock").clone().expect("a host key");
    (ssh, sftp, seen)
}

async fn names(sftp: &SftpSession, dir: &str) -> Vec<String> {
    let mut names: Vec<String> = sftp
        .read_dir(dir)
        .await
        .expect("a listing")
        .map(|entry| entry.file_name().to_string())
        .collect();
    names.sort();
    names
}

/// Run git on the repository at `dir` and nothing else: a git hook exports
/// `GIT_DIR` for the repository being pushed, and a child git would follow it.
fn git(dir: &Path, args: &[&str]) -> String {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            git.env_remove(name);
        }
    }
    let out = git
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Start the face from a configuration file's text, with a tick short enough
/// that a test does not wait for it.
async fn start(config: &str) -> Started {
    let cfg: Config = toml::from_str(config).expect("the configuration parses");
    let mut plan = nefs::plan(&cfg).expect("the plan").expect("an SSH face");
    plan.sshd.tick = Duration::from_millis(20);
    nefs::start(plan).await.expect("start")
}

#[tokio::test(flavor = "multi_thread")]
async fn two_logins_save_and_land_and_a_restart_resumes() {
    if Command::new("git").arg("--version").output().is_err() {
        eprintln!("skipping: git is not on PATH");
        return;
    }
    let dir = tempfile::tempdir().expect("a directory");
    let mut keys = BTreeMap::new();
    let mut published = BTreeMap::new();
    for login in ["alice", "bob"] {
        let key = PrivateKey::random(&mut rand010::rng(), Algorithm::Ed25519).expect("a key");
        let public = key
            .public_key()
            .to_openssh()
            .expect("an authorized_keys line");
        published.insert(login.to_owned(), public);
        keys.insert(login, key);
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let keys_url = format!("http://{}", listener.local_addr().expect("an address"));
    let key_server = tokio::spawn(serve_keys(listener, published));

    let config = format!(
        r#"
data_dir = "{data_dir}"

[sshd]
listen = "127.0.0.1:0"
allow = ["alice", "bob"]
quiet_secs = 0
keys_url = "{keys_url}"

[[volume]]
name = "notes"
trunk = "main"
land = "trunk"
[volume.access]
alice = "admin"
bob = "write"
"#,
        data_dir = dir.path().display()
    );
    let volume_git = dir.path().join("volumes/notes/git");

    let first = start(&config).await;
    let (_alice_ssh, alice, host_key) = sftp_as(first.addr, "alice", &keys["alice"]).await;
    let (_bob_ssh, bob, _) = sftp_as(first.addr, "bob", &keys["bob"]).await;
    assert_eq!(names(&alice, "/").await, ["notes"]);
    alice
        .write("/notes/alice.md", b"from alice")
        .await
        .expect("write");
    bob.write("/notes/bob.md", b"from bob")
        .await
        .expect("write");
    // Editor debris stays in alice's spool and is never committed.
    alice
        .write("/notes/.alice.md.swp", b"debris")
        .await
        .expect("write");

    // Each save is finished after the quiet period and landed by the merge
    // loop, which then rebases the other workspace onto it. So each login
    // comes to see the other's file with nobody asking.
    let landed = async {
        while names(&alice, "/notes").await != [".alice.md.swp", "alice.md", "bob.md"]
            || names(&bob, "/notes").await != ["alice.md", "bob.md"]
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(HANG_GUARD, landed)
        .await
        .expect("both changes land");
    assert_eq!(
        alice.read("/notes/bob.md").await.expect("read"),
        b"from bob"
    );

    // The volume's git directory is an ordinary repository: one commit per
    // landing on top of the first, each authored by its login, in a line.
    let mut authors: Vec<String> = git(&volume_git, &["log", "--format=%an", "main"])
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(authors.len(), 3, "{authors:?}");
    authors.truncate(2);
    authors.sort();
    assert_eq!(authors, ["alice", "bob"]);
    assert_eq!(git(&volume_git, &["rev-list", "--merges", "main"]), "");
    assert_eq!(
        git(
            &volume_git,
            &["for-each-ref", "--format=%(refname)", "refs/heads/"]
        ),
        "refs/heads/main"
    );
    assert!(!git(&volume_git, &["ls-tree", "-r", "--name-only", "main"]).contains(".swp"));

    drop((alice, bob));
    first.stop().await.expect("a clean stop");

    // A restart on the same data directory: the same host key, the same
    // volume, and alice's workspace with what only her spool held.
    let second = start(&config).await;
    let (_alice_ssh, alice, host_key_again) = sftp_as(second.addr, "alice", &keys["alice"]).await;
    assert_eq!(host_key.key_data(), host_key_again.key_data());
    assert_eq!(
        names(&alice, "/notes").await,
        [".alice.md.swp", "alice.md", "bob.md"]
    );
    assert_eq!(
        alice.read("/notes/.alice.md.swp").await.expect("read"),
        b"debris"
    );
    assert_eq!(
        alice.read("/notes/alice.md").await.expect("read"),
        b"from alice"
    );
    assert_eq!(
        git(&volume_git, &["rev-list", "--count", "main"]),
        "3",
        "a restart adds no commit"
    );

    drop(alice);
    second.stop().await.expect("a clean stop");
    key_server.abort();
}
