//! The merge loop against the in-memory reference volume.

use nessie_merge::{KEEP_OPERATIONS, Report, Wake, pass, run};
use nessie_repo::{
    CommitId, CommitInfo, Edit, Entry, LandOutcome, Operation, Pruned, Repo, RepoError, RepoPath,
    Side, Workspace, WorkspaceId,
};
use nessie_repo_mem::MemRepo;
use std::io::{Cursor, Read};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;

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

    let report = pass(&repo, &[]).expect("pass");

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
    assert!(!pass(&repo, &[]).expect("pass").is_quiet());

    let before = ops(&repo);
    let report = pass(&repo, &[]).expect("pass");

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
    let report = pass(&repo, std::slice::from_ref(&bob)).expect("pass");

    assert_eq!(landed(&report), ["bob"]);
    assert_eq!(
        report.conflicted,
        std::slice::from_ref(&alice),
        "reported once, however many rounds ran"
    );
    assert!(report.failed.is_empty());
    assert_eq!(read(&repo, &bob, "shared.txt"), "bob");
    assert_eq!(
        repo.trunk_log(10).expect("log").len(),
        2,
        "the conflicted change did not land"
    );
    assert!(
        repo.open_workspace(&alice).expect("open").pending.is_some(),
        "it waits where it is"
    );
}

#[test]
fn a_conflict_blocks_nobody_and_lands_once_its_owner_fixes_it() {
    let repo = MemRepo::new();
    let (alice, bob, carol) = (ws("alice"), ws("bob"), ws("carol"));
    save(&repo, &alice, "shared.txt", "alice");
    save(&repo, &bob, "shared.txt", "bob");
    pass(&repo, std::slice::from_ref(&alice)).expect("pass");

    save(&repo, &carol, "c.txt", "c");
    let report = pass(&repo, &[]).expect("pass");
    assert_eq!(
        landed(&report),
        ["carol"],
        "someone else's conflict does not hold carol back"
    );
    assert_eq!(report.conflicted, std::slice::from_ref(&bob));

    save(&repo, &bob, "shared.txt", "both");
    let report = pass(&repo, &[]).expect("pass");
    assert_eq!(landed(&report), ["bob"]);
    assert!(report.conflicted.is_empty());
    assert_eq!(read(&repo, &alice, "shared.txt"), "both");
}

/// A volume that fails on demand, to show a failure stays inside its workspace.
struct Flaky {
    inner: MemRepo,
    broken: WorkspaceId,
    lands: AtomicUsize,
    list_fails: AtomicBool,
    prunes: AtomicUsize,
}

impl Flaky {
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
    fn apply(&self, workspace: &WorkspaceId, edits: Vec<Edit>) -> Result<Workspace, RepoError> {
        self.inner.apply(workspace, edits)
    }
    fn finish(&self, workspace: &WorkspaceId, description: &str) -> Result<Workspace, RepoError> {
        self.inner.finish(workspace, description)
    }
    fn rebase(&self, workspace: &WorkspaceId) -> Result<Workspace, RepoError> {
        self.inner.rebase(workspace)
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

    let report = pass(&repo, &[]).expect("pass");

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
    assert!(matches!(pass(&repo, &[]), Err(RepoError::Backend(_))));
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
    run(&repo, &wake, |report| {
        reports.push((landed(report).join(","), report.conflicted.clone()))
    });

    assert_eq!(
        reports,
        [("bob".to_owned(), vec![alice.clone()])],
        "one pass, bob first"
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
    run(&repo, &wake, |_| calls += 1);
    assert_eq!(calls, 0, "nothing to report from a failed pass");
}

#[test]
fn an_idle_wake_reports_nothing() {
    let repo = MemRepo::new();
    let (send, wake) = mpsc::channel();
    send.send(Wake::Changed).expect("send");
    drop(send);
    let mut calls = 0;
    run(&repo, &wake, |_| calls += 1);
    assert_eq!(calls, 0);
}
