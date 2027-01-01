//! What every test file shares: a mount over a temporary spool, on a
//! repository that can count reads, fail an apply, and run a step while an
//! apply is in flight.

// Each test file uses its own part of this.
#![allow(dead_code)]

use nessie_repo::{
    CommitId, CommitInfo, Delta, Edit, Entry, LandOutcome, Operation, Pruned, Repo, RepoError,
    RepoPath, Side, Verdict, Workspace, WorkspaceId,
};
use nessie_repo_mem::MemRepo;
use nessie_workspace::{Mount, OpenFlags, Options};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

/// A step to run once, after the next apply has landed and before it returns.
type Step = Box<dyn FnOnce() + Send>;

/// `MemRepo` with switches for the tests.
#[derive(Default)]
pub struct Probe {
    inner: MemRepo,
    pub fail_apply: AtomicBool,
    pub reads: AtomicUsize,
    pub after_apply: Mutex<Option<Step>>,
}

impl Repo for Probe {
    fn trunk(&self) -> Result<CommitId, RepoError> {
        self.inner.trunk()
    }
    fn trunk_log(&self, limit: usize) -> Result<Vec<CommitInfo>, RepoError> {
        self.inner.trunk_log(limit)
    }
    fn workspaces(&self) -> Result<Vec<Workspace>, RepoError> {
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
        self.reads.fetch_add(1, Ordering::SeqCst);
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
        if self.fail_apply.load(Ordering::SeqCst) {
            return Err(RepoError::Backend("apply switched off".to_owned()));
        }
        let applied = self.inner.apply(workspace, edits)?;
        let step = self.after_apply.lock().expect("step lock").take();
        if let Some(step) = step {
            step();
        }
        Ok(applied)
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
        self.inner.prune(keep)
    }
}

/// The time every mount in the tests was "created": fixed, so no test reads a clock.
pub fn epoch() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000)
}

pub fn path(s: &str) -> RepoPath {
    s.parse().expect("valid path")
}

pub fn id(login: &str) -> WorkspaceId {
    WorkspaceId::new(login, "laptop").expect("valid id")
}

pub fn mount(repo: &Arc<Probe>, id: &WorkspaceId, spool: &Path) -> Arc<Mount> {
    let repo: Arc<dyn Repo> = Arc::clone(repo) as _;
    let mount = Mount::open(repo, id.clone(), spool.to_path_buf(), Options::new(epoch()));
    Arc::new(mount.expect("mount"))
}

/// One workspace, `alice/laptop`, mounted over a fresh spool.
pub struct Fixture {
    pub repo: Arc<Probe>,
    pub dir: TempDir,
    pub id: WorkspaceId,
    pub mount: Arc<Mount>,
}

pub fn fixture() -> Fixture {
    let repo = Arc::new(Probe::default());
    let dir = TempDir::new().expect("temp dir");
    let id = id("alice");
    let mount = mount(&repo, &id, dir.path());
    Fixture {
        repo,
        dir,
        id,
        mount,
    }
}

impl Fixture {
    /// How many operations the repository has logged.
    pub fn ops(&self) -> usize {
        self.repo.operations(usize::MAX).expect("operations").len()
    }

    /// The content of a file in the repository's working copy, if it is there.
    pub fn in_repo(&self, p: &str) -> Option<Vec<u8>> {
        let mut data = Vec::new();
        let mut file = self.repo.read(&self.id, &path(p)).ok()?;
        file.read_to_end(&mut data).expect("read");
        Some(data)
    }

    /// A second mount over the same spool, as after a restart.
    pub fn remount(&self) -> Arc<Mount> {
        mount(&self.repo, &self.id, self.dir.path())
    }
}

pub const WRITE: OpenFlags = OpenFlags {
    read: false,
    write: true,
    append: false,
    create: true,
    truncate: true,
    exclusive: false,
};

pub const READ: OpenFlags = OpenFlags {
    read: true,
    write: false,
    append: false,
    create: false,
    truncate: false,
    exclusive: false,
};

/// Save `data` as the whole content of `p`, the way an upload does: missing
/// directories are made first.
pub fn put(mount: &Mount, p: &str, data: &[u8]) {
    let mut dir = RepoPath::root();
    let above = p.rsplit_once('/').map_or("", |(above, _)| above);
    for name in above.split('/').filter(|name| !name.is_empty()) {
        dir = dir.join(name).expect("valid name");
        if mount.stat(&dir).is_err() {
            mount.mkdir(&dir).expect("mkdir");
        }
    }
    let handle = mount.open_file(&path(p), WRITE).expect("open for write");
    mount.write(handle, 0, data).expect("write");
    mount.close(handle).expect("close");
}

/// The whole content of `p` as the mount serves it.
pub fn get(mount: &Mount, p: &str) -> Vec<u8> {
    let handle = mount.open_file(&path(p), READ).expect("open for read");
    let data = mount.read(handle, 0, 1 << 20).expect("read");
    mount.close(handle).expect("close");
    data
}

/// The names in a directory of the merged view.
pub fn names(mount: &Mount, dir: &str) -> Vec<String> {
    let entries = mount.read_dir(&path(dir)).expect("read_dir");
    entries.into_iter().map(|e| e.name).collect()
}
