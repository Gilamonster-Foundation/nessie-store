//! What `Server::bind` refuses to start with.

use crate::harness::{config, keys_for, volume};
use nessie_repo_mem::MemRepo;
use nessie_sshd::{Error, Role, Server};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::unbounded_channel;

#[tokio::test]
async fn a_bad_configuration_is_refused_at_bind() {
    let dir = tempfile::tempdir().expect("a directory");
    let repo = Arc::new(MemRepo::new());
    let (source, _) = keys_for(&["alice"]);
    let (sender, _finished) = unbounded_channel();
    let named = |name| volume(name, &repo, &[("alice", Role::Write)], &sender);
    let good = || config(dir.path(), &["alice"]);

    let mut no_tick = good();
    no_tick.tick = Duration::ZERO;
    for (config, volumes) in [
        (no_tick, vec![named("vol")]),
        (good(), vec![named("vol"), named("vol")]),
        (good(), vec![named("../outside")]),
        (good(), vec![named("")]),
    ] {
        let refused = Server::bind(config, volumes, source.clone()).await;
        assert!(matches!(refused, Err(Error::Config(_))));
    }

    std::fs::write(dir.path().join("ssh_host_ed25519_key"), "not a key").expect("write");
    let refused = Server::bind(good(), vec![named("vol")], source).await;
    assert!(
        matches!(refused, Err(Error::HostKey(_))),
        "a broken key is not replaced"
    );
}
