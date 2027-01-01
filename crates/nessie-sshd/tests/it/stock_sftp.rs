//! The stock OpenSSH `sftp` client against the server.

use crate::harness::{Fixture, HANG_GUARD};
use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;

async fn runs(program: &str, probe: &str) -> bool {
    Command::new(program)
        .arg(probe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok()
}

fn text(path: &Path) -> &str {
    path.to_str().expect("a UTF-8 path")
}

#[tokio::test]
async fn openssh_sftp_puts_lists_renames_gets_and_removes() {
    if !(runs("sftp", "-V").await && runs("ssh-keygen", "-V").await) {
        println!("skipped: sftp or ssh-keygen is not on PATH");
        return;
    }
    let fx = Fixture::start(&["alice"]).await;
    let work = tempfile::tempdir().expect("a directory");
    let (identity, local, back, batch) = (
        work.path().join("id"),
        work.path().join("local.bin"),
        work.path().join("back.bin"),
        work.path().join("batch"),
    );

    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f", text(&identity)])
        .stdin(Stdio::null())
        .status()
        .await
        .expect("ssh-keygen runs");
    assert!(made.success());
    let public = std::fs::read_to_string(identity.with_extension("pub")).expect("the public key");
    fx.source.add(
        "alice",
        &russh::keys::PrivateKey::read_openssh_file(&identity).expect("the key ssh-keygen made"),
    );
    assert!(public.starts_with("ssh-ed25519 "));

    let content: Vec<u8> = (0..300_000_u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&local, &content).expect("the local file");
    std::fs::write(
        &batch,
        format!(
            "put {local} /vol/a.bin\nls -l /vol\nrename /vol/a.bin /vol/b.bin\n\
             chmod 755 /vol/b.bin\nmkdir /vol/d\nln -s b.bin /vol/link\nls -l /vol\ndf /vol\n\
             get /vol/b.bin {back}\nrm /vol/b.bin\nrm /vol/link\nrmdir /vol/d\n",
            local = text(&local),
            back = text(&back),
        ),
    )
    .expect("the batch file");

    let port = fx.server.addr.port().to_string();
    let sftp = Command::new("sftp")
        .args([
            "-F",
            "/dev/null",
            "-P",
            &port,
            "-i",
            text(&identity),
            "-b",
            text(&batch),
        ])
        .args([
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
        ])
        .args([
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "IdentityAgent=none",
            "-o",
            "BatchMode=yes",
        ])
        .arg("alice@127.0.0.1")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(HANG_GUARD, sftp)
        .await
        .expect("sftp finishes")
        .expect("sftp runs");
    let (out, err) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(output.status.success(), "sftp failed:\n{out}\n{err}");
    assert!(out.contains("a.bin"), "ls shows the file:\n{out}");
    assert!(
        out.contains("alice"),
        "the listing names the login as owner:\n{out}"
    );
    let shown = |name: &str| {
        // `sftp -b` echoes its commands, so a listing line is one with an owner.
        out.lines()
            .rfind(|line| line.contains(" alice ") && line.ends_with(name))
            .and_then(|line| line.chars().next())
    };
    assert_eq!(
        (shown("link"), shown("b.bin"), shown("d")),
        (Some('l'), Some('-'), Some('d')),
        "each kind shows as itself:\n{out}"
    );
    assert_eq!(
        std::fs::read(&back).expect("the file sftp fetched"),
        content
    );

    let alice = fx.sftp("alice").await;
    assert!(crate::harness::names(&alice, "/vol").await.is_empty());
    fx.server.stop().await;
}
