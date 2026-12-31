//! The built-in verdicts: what the merge loop does with a conflict when
//! nobody has told it otherwise. No verdict loses a side.

use chrono::{DateTime, Utc};
use nessie_repo::{Repo, RepoError, RepoPath, Verdict, Workspace, WorkspaceId};
use std::fmt::Write as _;
use std::time::SystemTime;

/// A change that held conflicts and landed, with what was done about each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reconciled {
    /// The workspace the change came from.
    pub workspace: WorkspaceId,
    /// Each conflicted path and its verdict, in path order.
    pub verdicts: Vec<(RepoPath, Verdict)>,
}

/// Where the incoming side of the conflict at `path` goes when both sides are
/// kept: beside it, under a name that says whose it is and when. The
/// extension stays last, so an editor still knows the file.
///
/// `plan.md` becomes `plan.conflict-bob-20261231T093512Z.md`. `nth` counts
/// the names already tried, and adds `-2`, `-3` and so on.
fn sibling(path: &RepoPath, login: &str, stamp: &str, nth: usize) -> Result<RepoPath, RepoError> {
    let name = path.name().unwrap_or_default();
    let (stem, extension) = match name.rfind('.') {
        // A leading dot is a hidden file's name, not an extension.
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    let mut sibling = match path.parent() {
        Some(dir) if !dir.is_root() => format!("{dir}/"),
        _ => String::new(),
    };
    // Writing to a String cannot fail.
    let _ = write!(sibling, "{stem}.conflict-{login}-{stamp}");
    if nth > 0 {
        let _ = write!(sibling, "-{}", nth + 1);
    }
    sibling.push_str(extension);
    RepoPath::parse(&sibling)
}

/// The first sibling name for `path` that nothing in the workspace holds.
fn free_sibling(
    repo: &dyn Repo,
    id: &WorkspaceId,
    path: &RepoPath,
    stamp: &str,
) -> Result<RepoPath, RepoError> {
    let mut nth = 0;
    loop {
        let candidate = sibling(path, id.login(), stamp, nth)?;
        match repo.entry(id, &candidate) {
            Err(RepoError::NotFound(_)) => return Ok(candidate),
            Ok(_) => nth += 1,
            Err(other) => return Err(other),
        }
    }
}

/// The built-in verdict for every conflict the workspace holds.
///
/// - Both sides hold something: keep both. The trunk's side keeps the path
///   and the incoming side becomes a sibling file.
/// - One side removed the path and the other changed it: the change stays.
///   A removal has no bytes to lose.
/// - The sides are not known: no verdict, so the change waits.
pub(crate) fn builtin(
    repo: &dyn Repo,
    workspace: &Workspace,
    now: SystemTime,
) -> Result<Vec<(RepoPath, Verdict)>, RepoError> {
    let stamp = DateTime::<Utc>::from(now)
        .format("%Y%m%dT%H%M%SZ")
        .to_string();
    let mut verdicts = Vec::with_capacity(workspace.conflicts.len());
    for conflict in &workspace.conflicts {
        let Some(sides) = &conflict.sides else {
            continue;
        };
        let verdict = match (&sides.trunk, &sides.incoming) {
            (None, _) => Verdict::TakeIncoming,
            (_, None) => Verdict::TakeTrunk,
            _ => Verdict::KeepBoth {
                sibling: free_sibling(repo, &workspace.id, &conflict.path, &stamp)?,
            },
        };
        verdicts.push((conflict.path.clone(), verdict));
    }
    Ok(verdicts)
}

/// The description of the commit that applies `verdicts`, for a person
/// reading the trunk's history.
pub(crate) fn describe(id: &WorkspaceId, verdicts: &[(RepoPath, Verdict)]) -> String {
    let login = id.login();
    let mut text = format!("Reconcile {login}'s change with the trunk\n\n");
    for (path, verdict) in verdicts {
        let _ = match verdict {
            Verdict::KeepBoth { sibling } => {
                writeln!(text, "{path}: kept both, {login}'s is {sibling}")
            }
            Verdict::TakeTrunk => writeln!(text, "{path}: kept the trunk's"),
            Verdict::TakeIncoming => writeln!(text, "{path}: kept {login}'s"),
        };
    }
    text.push_str("\nNefs-Rule: builtin\n");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sibling_keeps_the_directory_and_the_extension() {
        let name = |path: &str, nth| {
            let path = RepoPath::parse(path).expect("valid path");
            sibling(&path, "bob", "20261231T093512Z", nth)
                .expect("a valid sibling")
                .to_string()
        };
        assert_eq!(name("plan.md", 0), "plan.conflict-bob-20261231T093512Z.md");
        assert_eq!(
            name("docs/a/plan.md", 1),
            "docs/a/plan.conflict-bob-20261231T093512Z-2.md"
        );
        assert_eq!(
            name("src/archive.tar.gz", 0),
            "src/archive.tar.conflict-bob-20261231T093512Z.gz"
        );
        assert_eq!(
            name("Makefile", 0),
            "Makefile.conflict-bob-20261231T093512Z"
        );
        assert_eq!(name(".env", 2), ".env.conflict-bob-20261231T093512Z-3");
    }
}
