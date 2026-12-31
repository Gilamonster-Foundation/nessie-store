//! The key cache against a key source that fails or changes.

use crate::harness::{Fixture, login_as, new_key};
use std::fs::File;
use std::time::{Duration, SystemTime};

/// Make the cached keys of `login` look as if they were fetched `by` ago.
fn age(fx: &Fixture, login: &str, by: Duration) {
    File::options()
        .write(true)
        .open(fx.dir.path().join("keys").join(login))
        .expect("the cache file")
        .set_modified(SystemTime::now() - by)
        .expect("set the time");
}

#[tokio::test]
async fn cached_keys_outlive_a_failing_source() {
    let fx = Fixture::start(&["alice", "bob"]).await;
    let addr = fx.server.addr;

    assert!(login_as(addr, "alice", &fx.keys["alice"]).await.is_some());
    assert_eq!(fx.source.calls(), 1);

    fx.source.fail(true);
    // Old enough that the server asks the source again, and gets nothing.
    age(&fx, "alice", Duration::from_secs(3 * 60 * 60));
    assert!(login_as(addr, "alice", &fx.keys["alice"]).await.is_some());
    assert_eq!(fx.source.calls(), 2, "the source was asked and failed");

    // Bob never logged in, so there is nothing to fall back on.
    assert!(login_as(addr, "bob", &fx.keys["bob"]).await.is_none());

    fx.server.stop().await;
}

#[tokio::test]
async fn a_key_added_at_the_source_works_on_the_next_attempt() {
    let fx = Fixture::start(&["alice"]).await;
    let addr = fx.server.addr;
    assert!(login_as(addr, "alice", &fx.keys["alice"]).await.is_some());

    let laptop = new_key();
    fx.source.add("alice", &laptop);
    // The cache was written a minute ago and does not list the new key.
    age(&fx, "alice", Duration::from_secs(60));
    assert!(login_as(addr, "alice", &laptop).await.is_some());
    assert_eq!(
        fx.source.calls(),
        2,
        "the unknown key made the server ask again"
    );
    assert!(login_as(addr, "alice", &fx.keys["alice"]).await.is_some());

    fx.server.stop().await;
}
