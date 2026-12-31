//! Small helpers shared by the suites.

use nessie_repo::{CommitId, Edit, EntryKind, LandOutcome, Repo, RepoPath, Workspace, WorkspaceId};
use std::io::{Cursor, Read};

pub(crate) fn ws(login: &str, name: &str) -> WorkspaceId {
    WorkspaceId::new(login, name).expect("the suite uses valid workspace ids")
}

pub(crate) fn path(p: &str) -> RepoPath {
    RepoPath::parse(p).expect("the suite uses valid paths")
}

pub(crate) fn write_edit(p: &str, contents: &[u8]) -> Edit {
    Edit::Write {
        path: path(p),
        contents: Box::new(Cursor::new(contents.to_vec())),
        executable: false,
    }
}

/// Save one file into the workspace's working copy.
pub(crate) fn write(repo: &dyn Repo, id: &WorkspaceId, p: &str, contents: &[u8]) -> Workspace {
    repo.apply(id, vec![write_edit(p, contents)])
        .expect("writing a file should succeed")
}

pub(crate) fn read(repo: &dyn Repo, id: &WorkspaceId, p: &str) -> Vec<u8> {
    let mut out = Vec::new();
    repo.read(id, &path(p))
        .unwrap_or_else(|e| panic!("reading {p} should succeed: {e}"))
        .read_to_end(&mut out)
        .expect("reading the file stream should succeed");
    out
}

pub(crate) fn kind(repo: &dyn Repo, id: &WorkspaceId, p: &str) -> EntryKind {
    repo.entry(id, &path(p))
        .unwrap_or_else(|e| panic!("entry({p}) should succeed: {e}"))
        .kind
}

pub(crate) fn names(repo: &dyn Repo, id: &WorkspaceId, dir: &str) -> Vec<String> {
    repo.list(id, &path(dir))
        .unwrap_or_else(|e| panic!("list({dir}) should succeed: {e}"))
        .into_iter()
        .map(|e| e.name)
        .collect()
}

pub(crate) fn trunk(repo: &dyn Repo) -> CommitId {
    repo.trunk().expect("trunk should succeed")
}

/// How many operations the log holds.
pub(crate) fn op_count(repo: &dyn Repo) -> usize {
    repo.operations(usize::MAX)
        .expect("operations should succeed")
        .len()
}

/// Rebase the workspace and land its pending change against the current trunk.
pub(crate) fn rebase_and_land(repo: &dyn Repo, id: &WorkspaceId) -> LandOutcome {
    repo.rebase(id).expect("rebase should succeed");
    repo.land(id, &trunk(repo)).expect("land should succeed")
}

/// Save one file, finish, rebase and land it. Panics unless it lands.
pub(crate) fn land_file(repo: &dyn Repo, id: &WorkspaceId, p: &str, contents: &[u8]) -> CommitId {
    write(repo, id, p, contents);
    repo.finish(id, &format!("add {p}"))
        .expect("finish should succeed");
    match rebase_and_land(repo, id) {
        LandOutcome::Landed { trunk } => trunk,
        other => panic!("landing {p} should succeed, got {other:?}"),
    }
}
