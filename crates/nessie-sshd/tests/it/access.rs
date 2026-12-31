//! Roles: what a login sees and may change.

use crate::harness::{
    Running, code, config, finished_with, keys_for, land, login_as, names, sftp, volume,
};
use nessie_repo::LandOutcome;
use nessie_repo_mem::MemRepo;
use nessie_sshd::Role;
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use std::sync::Arc;
use tokio::sync::mpsc::unbounded_channel;

#[tokio::test]
async fn a_volume_without_a_role_does_not_exist_and_a_reader_cannot_write() {
    let dir = tempfile::tempdir().expect("a directory");
    let (team, secret) = (Arc::new(MemRepo::new()), Arc::new(MemRepo::new()));
    let (source, keys) = keys_for(&["alice", "bob"]);
    let (sender, mut finished) = unbounded_channel();
    let volumes = vec![
        volume(
            "team",
            &team,
            &[("alice", Role::Write), ("bob", Role::Read)],
            &sender,
        ),
        volume("secret", &secret, &[("alice", Role::Write)], &sender),
    ];
    let server = Running::start(config(dir.path(), &["alice", "bob"]), volumes, source).await;

    let mut ssh = login_as(server.addr, "alice", &keys["alice"])
        .await
        .expect("alice");
    let alice = sftp(&mut ssh).await;
    assert_eq!(names(&alice, "/").await, ["secret", "team"]);
    alice
        .write("/team/shared.md", b"for everyone")
        .await
        .expect("write");
    alice
        .write("/secret/key.md", b"for alice")
        .await
        .expect("write");
    finished_with(&mut finished, &team, "alice", "shared.md", b"for everyone").await;
    assert!(matches!(land(&team, "alice"), LandOutcome::Landed { .. }));

    // Nothing is made, removed or renamed directly under `/`, by anyone.
    assert_eq!(
        code(alice.create_dir("/new").await),
        StatusCode::PermissionDenied
    );
    assert_eq!(
        code(alice.remove_dir("/team").await),
        StatusCode::PermissionDenied
    );
    assert_eq!(
        code(alice.rename("/team", "/crew").await),
        StatusCode::PermissionDenied
    );
    assert_eq!(
        code(alice.create("/loose.md").await),
        StatusCode::PermissionDenied
    );
    assert_eq!(
        code(alice.rename("/team/shared.md", "/secret/shared.md").await),
        StatusCode::Failure,
        "a rename does not cross volumes"
    );
    // A volume's own directory takes a `setstat`, as `sshfs` sends after a mount.
    alice
        .set_metadata("/team", FileAttributes::empty())
        .await
        .expect("setstat");

    // Bob's workspace starts on the trunk alice's change landed on.
    let mut ssh = login_as(server.addr, "bob", &keys["bob"])
        .await
        .expect("bob");
    let bob = sftp(&mut ssh).await;
    assert_eq!(names(&bob, "/").await, ["team"]);
    assert_eq!(
        bob.read("/team/shared.md").await.expect("read"),
        b"for everyone"
    );
    assert!(
        bob.metadata("/team/shared.md")
            .await
            .expect("stat")
            .is_regular()
    );

    // The volume bob has no role on answers exactly like one that is not there.
    for hidden in ["/secret", "/nowhere"] {
        assert_eq!(code(bob.metadata(hidden).await), StatusCode::NoSuchFile);
        assert_eq!(code(bob.read_dir(hidden).await), StatusCode::NoSuchFile);
        let inside = format!("{hidden}/key.md");
        assert_eq!(
            code(bob.read(inside.as_str()).await),
            StatusCode::NoSuchFile
        );
        assert_eq!(
            code(bob.create(inside.as_str()).await),
            StatusCode::NoSuchFile
        );
        assert_eq!(
            code(bob.remove_file(inside.as_str()).await),
            StatusCode::NoSuchFile
        );
        assert_eq!(
            code(bob.remove_dir(hidden).await),
            StatusCode::PermissionDenied
        );
    }

    // A reader reads, and every change is refused.
    let denied = StatusCode::PermissionDenied;
    assert_eq!(code(bob.create("/team/mine.md").await), denied);
    assert_eq!(
        code(
            bob.open_with_flags("/team/shared.md", OpenFlags::WRITE)
                .await
        ),
        denied
    );
    assert_eq!(code(bob.remove_file("/team/shared.md").await), denied);
    assert_eq!(code(bob.create_dir("/team/dir").await), denied);
    assert_eq!(code(bob.remove_dir("/team/dir").await), denied);
    assert_eq!(
        code(bob.rename("/team/shared.md", "/team/x.md").await),
        denied
    );
    assert_eq!(code(bob.symlink("shared.md", "/team/link").await), denied);
    let chmod = FileAttributes {
        permissions: Some(0o755),
        ..FileAttributes::empty()
    };
    assert_eq!(
        code(bob.set_metadata("/team/shared.md", chmod.clone()).await),
        denied
    );
    let open = bob.open("/team/shared.md").await.expect("open to read");
    assert_eq!(code(open.set_metadata(chmod).await), denied);
    assert_eq!(
        bob.read("/team/shared.md").await.expect("read"),
        b"for everyone"
    );

    server.stop().await;
}

#[tokio::test]
async fn attributes_links_and_renames_go_through() {
    let fx = crate::harness::Fixture::start(&["alice"]).await;
    let alice = fx.sftp("alice").await;

    alice
        .write("/vol/run.sh", b"#!/bin/sh\n")
        .await
        .expect("write");
    let plain = alice.metadata("/vol/run.sh").await.expect("stat");
    assert_eq!(plain.permissions, Some(0o100_644));
    assert_eq!(
        (plain.uid, plain.gid, plain.size),
        (Some(1000), Some(1000), Some(10))
    );

    let chmod = FileAttributes {
        permissions: Some(0o700),
        uid: Some(0),
        gid: Some(0),
        ..FileAttributes::empty()
    };
    alice
        .set_metadata("/vol/run.sh", chmod)
        .await
        .expect("chmod and chown");
    assert_eq!(
        alice
            .metadata("/vol/run.sh")
            .await
            .expect("stat")
            .permissions,
        Some(0o100_755)
    );

    // The first argument is the target and the second the link, as OpenSSH sends them.
    alice.symlink("run.sh", "/vol/link").await.expect("symlink");
    assert_eq!(
        alice
            .read_link("/vol/link")
            .await
            .expect("readlink")
            .to_string(),
        "run.sh"
    );
    assert!(
        alice
            .symlink_metadata("/vol/link")
            .await
            .expect("lstat")
            .is_symlink()
    );

    // Plain rename replaces the target, as posix-rename does.
    alice.write("/vol/old.md", b"old").await.expect("write");
    alice.write("/vol/new.md", b"new").await.expect("write");
    alice
        .rename("/vol/new.md", "/vol/old.md")
        .await
        .expect("rename");
    assert_eq!(alice.read("/vol/old.md").await.expect("read"), b"new");
    assert!(
        alice
            .posix_rename("/vol/old.md", "/vol/final.md")
            .await
            .expect("posix-rename")
    );
    assert_eq!(names(&alice, "/vol").await, ["final.md", "link", "run.sh"]);

    assert!(alice.fs_info("/vol").await.expect("statvfs").is_some());
    assert_eq!(
        code(alice.metadata("/vol/.git/config").await),
        StatusCode::NoSuchFile
    );
    assert_eq!(
        code(alice.create("/vol/.git/config").await),
        StatusCode::Failure
    );
    assert_eq!(
        code(alice.metadata(&b"/vol/\xff"[..]).await),
        StatusCode::NoSuchFile
    );
    assert_eq!(
        alice
            .canonicalize("/vol/a/../../../x/./y")
            .await
            .expect("realpath")
            .to_string(),
        "/x/y"
    );

    fx.server.stop().await;
}
