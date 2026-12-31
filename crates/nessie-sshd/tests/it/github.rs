//! `GitHubKeys` against a local HTTP server that speaks just enough.

use nessie_sshd::{Error, GitHubKeys, KeySource};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::spawn_blocking;

const KEYS: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ\n\
                    ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G1sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X\n";

/// Answer every request: the two keys for `/alice.keys`, 404 for anything else.
async fn serve(listener: TcpListener) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut request = Vec::new();
        let mut chunk = [0; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            match socket.read(&mut chunk).await {
                Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                _ => break,
            }
        }
        let (status, body) = if request.starts_with(b"GET /alice.keys ") {
            ("200 OK", KEYS)
        } else {
            ("404 Not Found", "Not Found")
        };
        let reply = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(reply.as_bytes()).await;
    }
}

#[tokio::test]
async fn keys_are_fetched_and_an_unknown_login_is_an_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("an address"));
    let server = tokio::spawn(serve(listener));

    // The source blocks, so it is called the way the server calls it: from a
    // blocking thread.
    let source = GitHubKeys::with_base(base);
    let fetch = |login: &'static str| {
        let source = source.clone();
        spawn_blocking(move || source.keys(login))
    };
    assert_eq!(fetch("alice").await.expect("no panic").expect("keys"), KEYS);
    for refused in ["nobody", "not/a/login", ""] {
        let failed = fetch(refused).await.expect("no panic");
        assert!(
            matches!(failed, Err(Error::KeySource(_))),
            "{refused}: {failed:?}"
        );
    }
    server.abort();
}
