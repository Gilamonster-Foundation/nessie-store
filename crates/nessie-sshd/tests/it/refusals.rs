//! Everything that is not a known key asking for SFTP is refused, out loud.

use crate::harness::{Fixture, HANG_GUARD, connect, login_as, new_key, try_key};
use russh::client::AuthResult;
use russh::{ChannelMsg, MethodKind, MethodSet};

#[tokio::test]
async fn a_login_off_the_allowlist_is_refused_before_any_key_is_fetched() {
    let fx = Fixture::start(&["alice"]).await;
    let mallory = new_key();
    fx.source.add("mallory", &mallory);

    assert!(
        login_as(fx.server.addr, "mallory", &mallory)
            .await
            .is_none()
    );
    // Not a name at all: it must not reach the cache directory either.
    assert!(
        login_as(fx.server.addr, "../alice", &fx.keys["alice"])
            .await
            .is_none()
    );
    assert_eq!(fx.source.calls(), 0, "the key source was never asked");

    fx.server.stop().await;
}

#[tokio::test]
async fn an_unlisted_key_a_password_and_no_credentials_are_refused() {
    let fx = Fixture::start(&["alice"]).await;
    let only_keys = MethodSet::from(&[MethodKind::PublicKey][..]);

    assert!(
        login_as(fx.server.addr, "alice", &new_key())
            .await
            .is_none()
    );

    let (mut ssh, _) = connect(fx.server.addr).await;
    match ssh
        .authenticate_password("alice", "hunter2")
        .await
        .expect("an answer")
    {
        AuthResult::Failure {
            remaining_methods, ..
        } => assert_eq!(remaining_methods, only_keys),
        AuthResult::Success => panic!("a password logged in"),
    }
    assert!(
        !ssh.authenticate_none("alice")
            .await
            .expect("an answer")
            .success()
    );

    // The same connection still takes the right key.
    assert!(
        try_key(&mut ssh, "alice", &fx.keys["alice"])
            .await
            .success()
    );
    fx.server.stop().await;
}

/// Wait for the answer to the one request sent on `channel`.
async fn answer(channel: &mut russh::Channel<russh::client::Msg>) -> ChannelMsg {
    loop {
        let message = tokio::time::timeout(HANG_GUARD, channel.wait())
            .await
            .expect("the server answers instead of staying silent")
            .expect("an answer before the channel closes");
        if matches!(message, ChannelMsg::Success | ChannelMsg::Failure) {
            return message;
        }
    }
}

#[tokio::test]
async fn a_shell_a_command_a_forward_and_other_subsystems_get_a_failure() {
    let fx = Fixture::start(&["alice"]).await;
    let ssh = login_as(fx.server.addr, "alice", &fx.keys["alice"])
        .await
        .expect("the login is accepted");

    let mut channel = ssh.channel_open_session().await.expect("a channel");
    channel.request_shell(true).await.expect("the request");
    assert!(matches!(answer(&mut channel).await, ChannelMsg::Failure));

    let mut channel = ssh.channel_open_session().await.expect("a channel");
    channel.exec(true, "id").await.expect("the request");
    assert!(matches!(answer(&mut channel).await, ChannelMsg::Failure));

    let mut channel = ssh.channel_open_session().await.expect("a channel");
    channel
        .request_subsystem(true, "netconf")
        .await
        .expect("the request");
    assert!(matches!(answer(&mut channel).await, ChannelMsg::Failure));
    channel
        .request_pty(true, "xterm", 80, 24, 0, 0, &[])
        .await
        .expect("the request");
    assert!(matches!(answer(&mut channel).await, ChannelMsg::Failure));
    channel
        .set_env(true, "LANG", "C")
        .await
        .expect("the request");
    assert!(matches!(answer(&mut channel).await, ChannelMsg::Failure));
    channel.agent_forward(true).await.expect("the request");
    assert!(matches!(answer(&mut channel).await, ChannelMsg::Failure));
    channel
        .request_x11(true, false, "MIT-MAGIC-COOKIE-1", "00", 0)
        .await
        .expect("the request");
    assert!(matches!(answer(&mut channel).await, ChannelMsg::Failure));
    // After all that the same channel still gets SFTP.
    channel
        .request_subsystem(true, "sftp")
        .await
        .expect("the request");
    assert!(matches!(answer(&mut channel).await, ChannelMsg::Success));

    let direct = ssh
        .channel_open_direct_tcpip("127.0.0.1", 22, "127.0.0.1", 0)
        .await;
    assert!(
        matches!(direct, Err(russh::Error::ChannelOpenFailure(_))),
        "direct-tcpip: {:?}",
        direct.err()
    );
    let socket = ssh
        .channel_open_direct_streamlocal("/run/example.sock")
        .await;
    assert!(matches!(socket, Err(russh::Error::ChannelOpenFailure(_))));
    assert!(
        ssh.tcpip_forward("127.0.0.1", 0).await.is_err(),
        "tcpip-forward"
    );
    let forward = ssh.streamlocal_forward("/run/example.sock").await;
    assert!(forward.is_err(), "streamlocal-forward");

    fx.server.stop().await;
}
