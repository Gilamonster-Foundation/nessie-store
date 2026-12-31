//! A restart on the same data directory carries on where the last run stopped.

use crate::harness::{
    Running, committed, config, connect, finished_with, keys_for, login_as, names, sftp, volume,
    workspace,
};
use nessie_repo::Repo as _;
use nessie_repo_mem::MemRepo;
use nessie_sshd::Role;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::mpsc::unbounded_channel;

#[tokio::test]
async fn the_host_key_and_the_spool_survive_a_restart() {
    let dir = tempfile::tempdir().expect("a directory");
    let repo = Arc::new(MemRepo::new());
    let (source, keys) = keys_for(&["alice"]);
    let (sender, _finished) = unbounded_channel();
    let start = || {
        // A quiet period no test outlasts: nothing is finished by a tick.
        let mut config = config(dir.path(), &["alice"]);
        config.quiet = Duration::from_secs(60 * 60);
        let volumes = vec![volume("vol", &repo, &[("alice", Role::Write)], &sender)];
        Running::start(config, volumes, source.clone())
    };

    let first = start().await;
    let (_, host_key) = connect(first.addr).await;
    let mut ssh = login_as(first.addr, "alice", &keys["alice"])
        .await
        .expect("alice");
    let alice = sftp(&mut ssh).await;
    alice.write("/vol/saved.md", b"saved").await.expect("write");
    // Editor debris is never flushed: it lives only in the spool.
    alice
        .write("/vol/.saved.md.swp", b"unflushed")
        .await
        .expect("write");
    // A second connection of the login shares the mount, so it sees what
    // the first one wrote and no flush has carried anywhere.
    let mut second_ssh = login_as(first.addr, "alice", &keys["alice"])
        .await
        .expect("alice");
    let second = sftp(&mut second_ssh).await;
    let seen = second.read("/vol/.saved.md.swp").await.expect("read");
    assert_eq!(seen, b"unflushed");
    // And a file the client still has open when the server goes down.
    let mut open = alice.create("/vol/open.md").await.expect("open");
    open.write_all(b"still open").await.expect("write");
    open.flush().await.expect("the server has the bytes");
    first.stop().await;

    // Shutdown closed what was open and flushed the mount: with this quiet
    // period no tick did it.
    let flushed = |path| committed(&repo, &workspace("alice"), path);
    assert_eq!(flushed("saved.md").as_deref(), Some(&b"saved"[..]));
    assert_eq!(flushed("open.md").as_deref(), Some(&b"still open"[..]));
    assert_eq!(flushed(".saved.md.swp"), None);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let key_file = dir.path().join("ssh_host_ed25519_key");
        let mode = std::fs::metadata(key_file)
            .expect("the host key file")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let second = start().await;
    let (_, host_key_again) = connect(second.addr).await;
    assert_eq!(host_key.key_data(), host_key_again.key_data());

    let mut ssh = login_as(second.addr, "alice", &keys["alice"])
        .await
        .expect("alice");
    let alice = sftp(&mut ssh).await;
    assert_eq!(
        names(&alice, "/vol").await,
        [".saved.md.swp", "open.md", "saved.md"]
    );
    assert_eq!(
        alice.read("/vol/.saved.md.swp").await.expect("read"),
        b"unflushed"
    );
    assert_eq!(alice.read("/vol/saved.md").await.expect("read"), b"saved");
    second.stop().await;
}

#[tokio::test]
async fn what_was_saved_before_a_restart_is_finished_without_a_reconnect() {
    let dir = tempfile::tempdir().expect("a directory");
    let repo = Arc::new(MemRepo::new());
    let (source, keys) = keys_for(&["alice"]);
    let (sender, mut finished) = unbounded_channel();
    let start = |quiet| {
        let mut config = config(dir.path(), &["alice"]);
        config.quiet = quiet;
        let volumes = vec![volume("vol", &repo, &[("alice", Role::Write)], &sender)];
        Running::start(config, volumes, source.clone())
    };

    // A quiet period no test outlasts: the first run finishes nothing.
    let first = start(Duration::from_secs(60 * 60)).await;
    let mut ssh = login_as(first.addr, "alice", &keys["alice"])
        .await
        .expect("alice");
    let alice = sftp(&mut ssh).await;
    alice.write("/vol/saved.md", b"saved").await.expect("write");
    first.stop().await;
    let pending = |repo: &MemRepo| {
        let workspace = repo.open_workspace(&workspace("alice")).expect("open");
        workspace.pending.is_some()
    };
    assert!(!pending(&repo), "the first run only flushed");

    // Nobody connects to the second run. The spool left on disk is enough for
    // the server to pick the workspace up and finish the change.
    let second = start(Duration::ZERO).await;
    finished_with(&mut finished, &repo, "alice", "saved.md", b"saved").await;
    second.stop().await;
}
