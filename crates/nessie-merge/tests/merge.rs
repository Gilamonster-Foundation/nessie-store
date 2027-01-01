//! The merge loop against the in-memory reference volume.

use nessie_merge::{KEEP_OPERATIONS, Reconciled, Report, Wake, pass, run};
use nessie_repo::{
    CommitId, CommitInfo, Delta, Edit, Entry, LandOutcome, Operation, Pruned, Repo, RepoError,
    RepoPath, Side, Verdict, Workspace, WorkspaceId,
};
use nessie_repo_mem::MemRepo;
use std::cell::Cell;
use std::io::{Cursor, Read};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

/// 2026-12-31 09:35:12 UTC, the time every pass here is told it is.
fn now() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_798_709_712)
}

/// The name the losing side of `stem.txt` gets when `login` loses at that time.
fn sibling(stem: &str, login: &str) -> String {
    format!("{stem}.conflict-{login}-20261231T093512Z.txt")
}

fn ws(login: &str) -> WorkspaceId {
    WorkspaceId::new(login, "main").expect("valid id")
}

fn path(p: &str) -> RepoPath {
    RepoPath::parse(p).expect("valid path")
}

/// Save one file and finish the change, as a client does.
fn save(repo: &dyn Repo, id: &WorkspaceId, p: &str, contents: &str) {
    repo.open_workspace(id).expect("open");
    let contents = Box::new(Cursor::new(contents.as_bytes().to_vec()));
    let edit = Edit::Write {
        path: path(p),
        contents,
        executable: false,
    };
    repo.apply(id, vec![edit]).expect("apply");
    repo.finish(id, &format!("{} saves {p}", id.login()))
        .expect("finish");
}

fn read(repo: &dyn Repo, id: &WorkspaceId, p: &str) -> String {
    let mut out = String::new();
    repo.read(id, &path(p))
        .expect("read")
        .read_to_string(&mut out)
        .expect("utf-8");
    out
}

fn ops(repo: &dyn Repo) -> usize {
    repo.operations(usize::MAX).expect("operations").len()
}

fn landed(report: &Report) -> Vec<&str> {
    report.landed.iter().map(|l| l.workspace.login()).collect()
}

#[test]
fn every_clean_change_lands_in_one_pass_and_everyone_ends_on_the_trunk() {
    let repo = MemRepo::new();
    let (alice, bob, carol) = (ws("alice"), ws("bob"), ws("carol"));
    save(&repo, &alice, "a.txt", "a");
    save(&repo, &bob, "b.txt", "b");
    repo.open_workspace(&carol).expect("open");

    let report = pass(&repo, &[], now(), &|_| {}).expect("pass");

    assert_eq!(landed(&report), ["alice", "bob"]);
    assert!(report.conflicted.is_empty() && report.failed.is_empty());
    let trunk = repo.trunk().expect("trunk");
    assert_eq!(
        report.landed[1].trunk, trunk,
        "the last landing is the trunk"
    );
    let log = repo.trunk_log(10).expect("log");
    assert_eq!(log.len(), 3, "the first commit and one per landing");
    assert!(
        log.iter().all(|c| c.parents.len() <= 1),
        "the trunk is a line"
    );
    for id in [&alice, &bob, &carol] {
        let workspace = repo.open_workspace(id).expect("open");
        assert_eq!(workspace.base, trunk, "{id} follows the trunk");
        assert!(workspace.pending.is_none());
        assert_eq!(read(&repo, id, "a.txt"), "a");
        assert_eq!(read(&repo, id, "b.txt"), "b");
    }
}

#[test]
fn a_pass_with_nothing_to_do_is_quiet_and_logs_nothing() {
    let repo = MemRepo::new();
    save(&repo, &ws("alice"), "a.txt", "a");
    assert!(!pass(&repo, &[], now(), &|_| {}).expect("pass").is_quiet());

    let before = ops(&repo);
    let report = pass(&repo, &[], now(), &|_| {}).expect("pass");

    assert!(report.is_quiet(), "{report:?}");
    assert_eq!(ops(&repo), before, "an idle pass records no operation");
}

#[test]
fn the_workspace_that_finished_first_wins_the_same_file() {
    let repo = MemRepo::new();
    let (alice, bob) = (ws("alice"), ws("bob"));
    save(&repo, &alice, "shared.txt", "alice");
    save(&repo, &bob, "shared.txt", "bob");

    // Id order would serve alice first. Bob finished first, so bob is named.
    let report = pass(&repo, std::slice::from_ref(&bob), now(), &|_| {}).expect("pass");

    assert_eq!(landed(&report), ["bob", "alice"], "both land, bob first");
    let kept = sibling("shared", "alice");
    assert_eq!(
        report.reconciled,
        [Reconciled {
            workspace: alice.clone(),
            verdicts: vec![(
                path("shared.txt"),
                Verdict::KeepBoth {
                    sibling: path(&kept)
                }
            )],
        }]
    );
    assert!(report.conflicted.is_empty() && report.failed.is_empty());
    for id in [&alice, &bob] {
        assert_eq!(
            read(&repo, id, "shared.txt"),
            "bob",
            "the first keeps the name"
        );
        assert_eq!(read(&repo, id, &kept), "alice", "the second is beside it");
    }
    let log = repo.trunk_log(10).expect("log");
    let told: Vec<(&str, &str)> = log
        .iter()
        .map(|c| {
            (
                c.author.as_str(),
                c.description.lines().next().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        told,
        [
            ("", "Reconcile alice's change with the trunk"),
            ("alice", "alice saves shared.txt"),
            ("bob", "bob saves shared.txt"),
            ("", "create volume"),
        ],
        "alice's change landed as she saved it, and the verdict is the volume's commit"
    );
    assert_eq!(
        log[0].description,
        format!(
            "Reconcile alice's change with the trunk\n\n\
             shared.txt: kept both, alice's is {kept}\n\n\
             Nefs-Rule: builtin\n"
        )
    );
}

/// The invariant: after a pass, no workspace holds a conflict and nothing
/// waits, however many changed the same file.
#[test]
fn no_conflict_survives_a_pass() {
    let repo = MemRepo::new();
    let all = [ws("alice"), ws("bob"), ws("carol"), ws("dave")];
    for id in &all {
        save(&repo, id, "shared.txt", id.login());
        save(&repo, id, &format!("{}.txt", id.login()), "mine");
    }

    let report = pass(&repo, &[], now(), &|_| {}).expect("pass");

    assert_eq!(landed(&report), ["alice", "bob", "carol", "dave"]);
    assert_eq!(report.reconciled.len(), 3, "everyone after the first");
    assert!(report.conflicted.is_empty() && report.failed.is_empty());
    let trunk = repo.trunk().expect("trunk");
    for workspace in repo.workspaces().expect("workspaces") {
        assert!(workspace.conflicts.is_empty(), "{} is clean", workspace.id);
        assert!(
            workspace.pending.is_none(),
            "{} waits for nothing",
            workspace.id
        );
        assert_eq!(workspace.base, trunk, "{} is on the trunk", workspace.id);
    }
    assert_eq!(read(&repo, &all[3], "shared.txt"), "alice");
    for loser in ["bob", "carol", "dave"] {
        assert_eq!(read(&repo, &all[0], &sibling("shared", loser)), loser);
    }
    assert!(pass(&repo, &[], now(), &|_| {}).expect("pass").is_quiet());
}

#[test]
fn a_removal_loses_to_a_change_and_nothing_else_is_written() {
    let repo = MemRepo::new();
    let (alice, bob, carol) = (ws("alice"), ws("bob"), ws("carol"));
    save(&repo, &carol, "one.txt", "start");
    save(&repo, &carol, "two.txt", "start");
    pass(&repo, &[], now(), &|_| {}).expect("pass");
    for id in [&alice, &bob] {
        repo.open_workspace(id).expect("open");
        repo.rebase(id).expect("rebase");
    }
    // Alice changes one and removes two. Bob does the opposite.
    let remove = |id: &WorkspaceId, p: &str| {
        let edit = Edit::Remove { path: path(p) };
        repo.apply(id, vec![edit]).expect("apply");
    };
    remove(&alice, "two.txt");
    save(&repo, &alice, "one.txt", "alice changed one");
    remove(&bob, "one.txt");
    save(&repo, &bob, "two.txt", "bob changed two");

    let report = pass(&repo, std::slice::from_ref(&alice), now(), &|_| {}).expect("pass");

    assert_eq!(landed(&report), ["alice", "bob"]);
    assert_eq!(
        report.reconciled[0].verdicts,
        [
            (path("one.txt"), Verdict::TakeTrunk),
            (path("two.txt"), Verdict::TakeIncoming),
        ]
    );
    for id in [&alice, &bob, &carol] {
        assert_eq!(read(&repo, id, "one.txt"), "alice changed one");
        assert_eq!(read(&repo, id, "two.txt"), "bob changed two");
        let names: Vec<String> = repo
            .list(id, &RepoPath::root())
            .expect("list")
            .into_iter()
            .map(|entry| entry.name)
            .collect();
        assert_eq!(names, ["one.txt", "two.txt"], "no sibling for a removal");
    }
}

#[test]
fn a_sibling_name_that_is_taken_gets_a_number() {
    let repo = MemRepo::new();
    let (alice, bob) = (ws("alice"), ws("bob"));
    save(&repo, &bob, &sibling("shared", "alice"), "already here");
    save(&repo, &bob, "shared.txt", "bob");
    save(&repo, &alice, "shared.txt", "alice");

    pass(&repo, std::slice::from_ref(&bob), now(), &|_| {}).expect("pass");

    let second = "shared.conflict-alice-20261231T093512Z-2.txt";
    assert_eq!(
        read(&repo, &bob, &sibling("shared", "alice")),
        "already here"
    );
    assert_eq!(read(&repo, &bob, second), "alice");
    assert_eq!(read(&repo, &bob, "shared.txt"), "bob");
}

/// A save can still be in its mount's spool when another login's change to
/// the same file lands. The pass asks for it before it rebases the workspace.
/// Without that the save went in afterwards, on top of the trunk's newer
/// file, and replaced it with no conflict and no sibling.
#[test]
fn a_save_that_was_not_committed_yet_still_conflicts_with_a_landing() {
    let repo = MemRepo::new();
    let (alice, bob) = (ws("alice"), ws("bob"));
    repo.open_workspace(&bob).expect("open");
    save(&repo, &alice, "shared.txt", "alice");
    let spooled = Cell::new(true);
    let flush = |id: &WorkspaceId| {
        if *id == bob && spooled.take() {
            let edit = Edit::Write {
                path: path("shared.txt"),
                contents: Box::new(Cursor::new(b"bob".to_vec())),
                executable: false,
            };
            repo.apply(id, vec![edit]).expect("apply");
        }
    };

    let report = pass(&repo, &[], now(), &flush).expect("pass");

    assert_eq!(landed(&report), ["alice", "bob"]);
    assert_eq!(report.reconciled.len(), 1);
    assert!(report.conflicted.is_empty() && report.failed.is_empty());
    for id in [&alice, &bob] {
        assert_eq!(read(&repo, id, "shared.txt"), "alice");
        assert_eq!(read(&repo, id, &sibling("shared", "bob")), "bob");
    }
    let bob_now = repo.open_workspace(&bob).expect("open");
    assert!(bob_now.pending.is_none() && bob_now.conflicts.is_empty());
    let log = repo.trunk_log(2).expect("log");
    assert_eq!(
        (log[1].author.as_str(), log[1].description.as_str()),
        (
            "bob",
            "1 file(s) changed here and on the trunk\n\nshared.txt"
        ),
        "sealed by the pass, under bob's name"
    );
}

/// A conflict whose sides the volume cannot name gets no verdict. It is
/// reported, it waits, and it holds nobody else up.
#[test]
fn a_conflict_with_no_known_sides_waits_and_blocks_nobody() {
    let repo = Flaky::new(ws("nobody"));
    repo.hide_sides.store(true, Ordering::SeqCst);
    let (alice, bob, carol) = (ws("alice"), ws("bob"), ws("carol"));
    save(&repo, &alice, "shared.txt", "alice");
    save(&repo, &bob, "shared.txt", "bob");
    save(&repo, &carol, "c.txt", "c");

    let report = pass(&repo, std::slice::from_ref(&alice), now(), &|_| {}).expect("pass");

    assert_eq!(landed(&report), ["alice", "carol"]);
    assert_eq!(
        report.conflicted,
        std::slice::from_ref(&bob),
        "reported once, however many rounds ran"
    );
    assert!(report.reconciled.is_empty() && report.failed.is_empty());
    assert!(
        repo.open_workspace(&bob).expect("open").pending.is_some(),
        "it waits where it is"
    );

    // Its owner can still settle it by saving over it, as before.
    save(&repo, &bob, "shared.txt", "both");
    let report = pass(&repo, &[], now(), &|_| {}).expect("pass");
    assert_eq!(landed(&report), ["bob"]);
    assert_eq!(read(&repo, &alice, "shared.txt"), "both");
}

/// A volume that fails on demand, to show a failure stays inside its workspace.
struct Flaky {
    inner: MemRepo,
    broken: WorkspaceId,
    lands: AtomicUsize,
    list_fails: AtomicBool,
    /// Report every conflict as one whose sides are not known.
    hide_sides: AtomicBool,
    prunes: AtomicUsize,
}

impl Flaky {
    fn hidden(&self, mut state: Workspace) -> Workspace {
        if self.hide_sides.load(Ordering::SeqCst) {
            state.conflicts.iter_mut().for_each(|c| c.sides = None);
        }
        state
    }

    fn new(broken: WorkspaceId) -> Self {
        let (lands, list_fails, prunes) = (
            AtomicUsize::new(0),
            AtomicBool::new(false),
            AtomicUsize::new(0),
        );
        Self {
            inner: MemRepo::new(),
            broken,
            lands,
            list_fails,
            hide_sides: AtomicBool::new(false),
            prunes,
        }
    }
}

impl Repo for Flaky {
    fn trunk(&self) -> Result<CommitId, RepoError> {
        self.inner.trunk()
    }
    fn trunk_log(&self, limit: usize) -> Result<Vec<CommitInfo>, RepoError> {
        self.inner.trunk_log(limit)
    }
    fn workspaces(&self) -> Result<Vec<Workspace>, RepoError> {
        if self.list_fails.load(Ordering::SeqCst) {
            return Err(RepoError::Backend("the disk is gone".to_owned()));
        }
        self.inner.workspaces()
    }
    fn open_workspace(&self, id: &WorkspaceId) -> Result<Workspace, RepoError> {
        self.inner.open_workspace(id)
    }
    fn entry(&self, workspace: &WorkspaceId, path: &RepoPath) -> Result<Entry, RepoError> {
        self.inner.entry(workspace, path)
    }
    fn list(&self, workspace: &WorkspaceId, dir: &RepoPath) -> Result<Vec<Entry>, RepoError> {
        self.inner.list(workspace, dir)
    }
    fn read(
        &self,
        workspace: &WorkspaceId,
        path: &RepoPath,
    ) -> Result<Box<dyn Read + Send>, RepoError> {
        self.inner.read(workspace, path)
    }
    fn read_side(
        &self,
        workspace: &WorkspaceId,
        path: &RepoPath,
        side: Side,
    ) -> Result<Box<dyn Read + Send>, RepoError> {
        self.inner.read_side(workspace, path, side)
    }
    fn submit(
        &self,
        workspace: &WorkspaceId,
        base: &CommitId,
        before: Vec<Edit>,
        edits: Vec<Edit>,
        description: &str,
    ) -> Result<Workspace, RepoError> {
        self.inner
            .submit(workspace, base, before, edits, description)
    }
    fn diff(&self, from: Option<&CommitId>, to: &CommitId) -> Result<Vec<Delta>, RepoError> {
        self.inner.diff(from, to)
    }
    fn read_at(
        &self,
        commit: &CommitId,
        path: &RepoPath,
    ) -> Result<Box<dyn Read + Send>, RepoError> {
        self.inner.read_at(commit, path)
    }
    fn apply(&self, workspace: &WorkspaceId, edits: Vec<Edit>) -> Result<Workspace, RepoError> {
        self.inner.apply(workspace, edits)
    }
    fn finish(&self, workspace: &WorkspaceId, description: &str) -> Result<Workspace, RepoError> {
        self.inner
            .finish(workspace, description)
            .map(|state| self.hidden(state))
    }
    fn rebase(&self, workspace: &WorkspaceId) -> Result<Workspace, RepoError> {
        self.inner.rebase(workspace).map(|state| self.hidden(state))
    }
    fn land(
        &self,
        workspace: &WorkspaceId,
        expected_trunk: &CommitId,
    ) -> Result<LandOutcome, RepoError> {
        self.lands.fetch_add(1, Ordering::SeqCst);
        if *workspace == self.broken {
            return Err(RepoError::Backend(
                "this workspace's storage failed".to_owned(),
            ));
        }
        self.inner.land(workspace, expected_trunk)
    }
    fn reconcile(
        &self,
        workspace: &WorkspaceId,
        expected_trunk: &CommitId,
        verdicts: Vec<(RepoPath, Verdict)>,
        description: &str,
    ) -> Result<LandOutcome, RepoError> {
        self.inner
            .reconcile(workspace, expected_trunk, verdicts, description)
    }
    fn operations(&self, limit: usize) -> Result<Vec<Operation>, RepoError> {
        self.inner.operations(limit)
    }
    fn prune(&self, keep: usize) -> Result<Pruned, RepoError> {
        self.prunes.fetch_add(1, Ordering::SeqCst);
        assert_eq!(keep, KEEP_OPERATIONS);
        self.inner.prune(keep)
    }
}

#[test]
fn a_failing_workspace_is_reported_once_and_the_rest_still_land() {
    let repo = Flaky::new(ws("alice"));
    save(&repo, &ws("alice"), "a.txt", "a");
    save(&repo, &ws("bob"), "b.txt", "b");
    save(&repo, &ws("carol"), "c.txt", "c");

    let report = pass(&repo, &[], now(), &|_| {}).expect("pass");

    assert_eq!(landed(&report), ["bob", "carol"]);
    assert_eq!(
        report.failed.len(),
        1,
        "not retried every round: {:?}",
        report.failed
    );
    assert_eq!(report.failed[0].workspace, ws("alice"));
    assert!(matches!(report.failed[0].error, RepoError::Backend(_)));
}

#[test]
fn a_volume_that_cannot_list_its_workspaces_fails_the_pass() {
    let repo = Flaky::new(ws("alice"));
    repo.list_fails.store(true, Ordering::SeqCst);
    assert!(matches!(
        pass(&repo, &[], now(), &|_| {}),
        Err(RepoError::Backend(_))
    ));
}

#[test]
fn the_loop_serves_wakes_in_order_survives_failures_and_ends_when_the_senders_go() {
    let repo = Flaky::new(ws("nobody"));
    let (alice, bob) = (ws("alice"), ws("bob"));
    save(&repo, &alice, "shared.txt", "alice");
    save(&repo, &bob, "shared.txt", "bob");
    let (send, wake) = mpsc::channel();
    // Queued before the loop starts, so one pass takes all of them together.
    for message in [
        Wake::Finished(bob.clone()),
        Wake::Finished(alice.clone()),
        Wake::Finished(bob.clone()),
    ] {
        send.send(message).expect("send");
    }
    send.send(Wake::Maintain).expect("send");
    drop(send);

    let mut reports = Vec::new();
    run(
        &repo,
        &wake,
        |_| {},
        |report| reports.push((landed(report).join(","), report.reconciled.len())),
    );

    assert_eq!(
        reports,
        [("bob,alice".to_owned(), 1)],
        "one pass, bob first, and alice's change reconciled after it"
    );
    assert_eq!(
        repo.prunes.load(Ordering::SeqCst),
        1,
        "maintenance ran once, after the pass"
    );

    // A volume that cannot be read does not end the loop: the next wake is served.
    let (send, wake) = mpsc::channel();
    repo.list_fails.store(true, Ordering::SeqCst);
    send.send(Wake::Changed).expect("send");
    drop(send);
    let mut calls = 0;
    run(&repo, &wake, |_| {}, |_| calls += 1);
    assert_eq!(calls, 0, "nothing to report from a failed pass");
}

#[test]
fn an_idle_wake_reports_nothing() {
    let repo = MemRepo::new();
    let (send, wake) = mpsc::channel();
    send.send(Wake::Changed).expect("send");
    drop(send);
    let mut calls = 0;
    run(&repo, &wake, |_| {}, |_| calls += 1);
    assert_eq!(calls, 0);
}
