//! Several logins on one volume: separate workspaces, one trunk.

use crate::harness::{Fixture, code, finished_with, land, login_as, names, relay, sftp, workspace};
use nessie_repo::{LandOutcome, Repo};
use russh_sftp::protocol::StatusCode;
use std::time::{Duration, SystemTime};

#[tokio::test]
async fn two_logins_work_side_by_side_and_both_land() {
    let mut fx = Fixture::start(&["alice", "bob"]).await;
    let (alice, bob) = (fx.sftp("alice").await, fx.sftp("bob").await);

    assert_eq!(names(&alice, "/").await, ["vol"]);
    assert_eq!(names(&bob, "/").await, ["vol"]);
    assert_eq!(
        alice.canonicalize(".").await.expect("realpath").to_string(),
        "/"
    );

    alice.create_dir("/vol/notes").await.expect("mkdir");
    alice
        .write("/vol/notes/a.md", b"from alice")
        .await
        .expect("write");
    bob.write("/vol/b.md", b"from bob").await.expect("write");
    assert_eq!(
        alice.read("/vol/notes/a.md").await.expect("read"),
        b"from alice"
    );
    assert_eq!(bob.read("/vol/b.md").await.expect("read"), b"from bob");

    // Each works in its own workspace until a change lands.
    assert_eq!(names(&alice, "/vol").await, ["notes"]);
    assert_eq!(names(&bob, "/vol").await, ["b.md"]);
    assert_eq!(
        code(bob.read("/vol/notes/a.md").await),
        StatusCode::NoSuchFile
    );

    // A second connection of the same login shares the workspace.
    let again = fx.sftp("alice").await;
    assert_eq!(
        again.read("/vol/notes/a.md").await.expect("read"),
        b"from alice"
    );

    finished_with(
        &mut fx.finished,
        &fx.repo,
        "alice",
        "notes/a.md",
        b"from alice",
    )
    .await;
    finished_with(&mut fx.finished, &fx.repo, "bob", "b.md", b"from bob").await;

    assert!(matches!(
        land(&fx.repo, "alice"),
        LandOutcome::Landed { .. }
    ));
    assert!(matches!(land(&fx.repo, "bob"), LandOutcome::Landed { .. }));
    let log = fx.repo.trunk_log(10).expect("the log");
    assert_eq!(
        log.len(),
        3,
        "the first commit of the volume and one per login"
    );
    assert_eq!(
        (log[0].author.as_str(), log[1].author.as_str()),
        ("bob", "alice")
    );
    assert_eq!(log[0].parents, [log[1].id.clone()]);
    assert_eq!(log[1].parents, [log[2].id.clone()]);
    assert!(log[2].parents.is_empty());

    fx.server.stop().await;
}

#[tokio::test]
async fn a_conflict_stays_in_one_workspace_and_blocks_nobody() {
    let mut fx = Fixture::start(&["alice", "bob", "carol"]).await;
    let (alice, bob) = (fx.sftp("alice").await, fx.sftp("bob").await);

    alice
        .write("/vol/plan.md", b"alice's plan")
        .await
        .expect("write");
    bob.write("/vol/plan.md", b"bob's plan")
        .await
        .expect("write");
    finished_with(
        &mut fx.finished,
        &fx.repo,
        "alice",
        "plan.md",
        b"alice's plan",
    )
    .await;
    finished_with(&mut fx.finished, &fx.repo, "bob", "plan.md", b"bob's plan").await;

    assert!(matches!(
        land(&fx.repo, "alice"),
        LandOutcome::Landed { .. }
    ));
    assert_eq!(land(&fx.repo, "bob"), LandOutcome::Conflicted);
    let conflicts = fx
        .repo
        .open_workspace(&workspace("bob"))
        .expect("bob")
        .conflicts;
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].path.as_str(), "plan.md");

    // Both connections keep working. Bob still sees the file, and is told
    // why he cannot read it.
    assert_eq!(names(&bob, "/vol").await, ["plan.md"]);
    match bob.read("/vol/plan.md").await {
        Err(e) => assert!(e.to_string().contains("conflicted"), "{e}"),
        Ok(content) => panic!("read a conflicted file: {content:?}"),
    }
    bob.write("/vol/other.md", b"still here")
        .await
        .expect("write");
    assert_eq!(
        alice.read("/vol/plan.md").await.expect("read"),
        b"alice's plan"
    );

    // A third login is not held up by bob's conflict.
    let carol = fx.sftp("carol").await;
    carol
        .write("/vol/carol.md", b"from carol")
        .await
        .expect("write");
    finished_with(
        &mut fx.finished,
        &fx.repo,
        "carol",
        "carol.md",
        b"from carol",
    )
    .await;
    assert!(matches!(
        land(&fx.repo, "carol"),
        LandOutcome::Landed { .. }
    ));
    assert_eq!(fx.repo.trunk_log(10).expect("the log")[0].author, "carol");

    fx.server.stop().await;
}

#[tokio::test]
async fn a_dropped_connection_does_not_leave_its_file_open() {
    use tokio::io::AsyncWriteExt as _;

    let mut fx = Fixture::start(&["alice"]).await;
    let (through, wire) = relay(fx.server.addr).await;
    let mut ssh = login_as(through, "alice", &fx.keys["alice"])
        .await
        .expect("the login is accepted");
    let sftp = sftp(&mut ssh).await;
    let mut file = sftp.create("/vol/draft.md").await.expect("open");
    file.write_all(b"half a thought").await.expect("write");
    file.flush().await.expect("the server has the bytes");

    // The connection is cut with the file still open. The client is kept
    // alive past the end of the test, so it is the cut and nothing the
    // client sends that the server reacts to.
    wire.abort();

    // A mount never flushes a file that is open for writing, so this only
    // completes if the server closed the file when the connection went.
    finished_with(
        &mut fx.finished,
        &fx.repo,
        "alice",
        "draft.md",
        b"half a thought",
    )
    .await;
    fx.server.stop().await;
    drop((file, sftp, ssh));
}

/// Two logins save the same file. Alice's change lands while Bob's save is
/// still in his spool, as it is for the whole quiet period. The merge pass
/// flushes Bob's mount before it rebases him, so the two conflict and both
/// are kept. Before, Bob's save was committed afterwards on top of Alice's
/// file and replaced it, with no conflict and nothing beside it.
#[tokio::test]
async fn a_save_still_in_the_spool_conflicts_with_a_landing_and_both_are_kept() {
    // A quiet period no test outlasts: no tick finishes anything.
    let fx = Fixture::start_quiet(&["alice", "bob"], Duration::from_secs(60 * 60)).await;
    let (alice, bob) = (fx.sftp("alice").await, fx.sftp("bob").await);
    alice
        .write("/vol/plan.md", b"alice's plan")
        .await
        .expect("write");
    bob.write("/vol/plan.md", b"bob's plan")
        .await
        .expect("write");

    let (repo, flush) = (fx.repo.clone(), fx.server.flush.clone());
    let report = tokio::task::spawn_blocking(move || {
        // Alice's quiet period ends: her mount flushes and finishes her change.
        flush("vol", &workspace("alice"));
        repo.finish(&workspace("alice"), "alice's plan")
            .expect("finish");
        // 2026-12-31 09:35:12 UTC.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_798_709_712);
        nessie_merge::pass(&*repo, &[], now, &|id| flush("vol", id)).expect("a pass")
    })
    .await
    .expect("the pass does not panic");

    let landed: Vec<&str> = report.landed.iter().map(|l| l.workspace.login()).collect();
    assert_eq!(landed, ["alice", "bob"]);
    assert_eq!(report.reconciled.len(), 1);
    let sibling = "plan.conflict-bob-20261231T093512Z.md";
    for mount in [&alice, &bob] {
        assert_eq!(names(mount, "/vol").await, [sibling, "plan.md"]);
        assert_eq!(
            mount.read("/vol/plan.md").await.expect("read"),
            b"alice's plan"
        );
        assert_eq!(
            mount.read(format!("/vol/{sibling}")).await.expect("read"),
            b"bob's plan"
        );
    }

    fx.server.stop().await;
}
