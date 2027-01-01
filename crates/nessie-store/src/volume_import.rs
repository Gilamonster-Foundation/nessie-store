//! `nessie-store volume import`: seed a new volume from an existing git
//! repository.
//!
//! The import is one way and happens once, into a volume that does not exist
//! yet. A volume's `git` directory is an ordinary bare repository, so the
//! import is a `git fetch` of one branch into it. Opening the volume
//! afterwards adopts the fetched branch as its trunk, with all of its history.
//!
//! Files are imported as git stores them. A Git LFS file arrives as its
//! pointer file and is served as one: nothing is smudged.

use crate::config::Config;
use anyhow::Context as _;
use nessie_repo::Repo as _;
use nessie_repo_jj::{JjConfig, JjRepo};
use std::path::Path;
use std::process::Command;

/// What an import brought in.
#[derive(Debug)]
pub struct Imported {
    /// The volume's trunk after the import, as a commit id in hex.
    pub trunk: String,
    /// How many commits the trunk's history holds.
    pub commits: usize,
}

/// A `git` command that reads only the repository at `dir`. Whatever `GIT_*`
/// variables this process was started with would point git somewhere else.
fn git_in(dir: &Path) -> Command {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            git.env_remove(name);
        }
    }
    git.arg("-C").arg(dir);
    git
}

/// Import `branch` of the git repository at `from` (a path or a URL) as the
/// history of the `[[volume]]` named `name`.
///
/// Run this before the daemon first serves the volume, never beside it: a
/// volume must not have two writers.
///
/// # Errors
///
/// No `[[volume]]` of that name, a volume that already exists on disk, a
/// `git` that is missing or fails, or a volume that cannot be created. A
/// failed import leaves no volume directory behind.
pub fn import(cfg: &Config, name: &str, from: &str, branch: &str) -> anyhow::Result<Imported> {
    let volume = cfg
        .volumes
        .iter()
        .find(|v| v.name == name)
        .with_context(|| format!("the configuration has no [[volume]] named {name:?}"))?;
    let dir = cfg.volume_dir(name);
    anyhow::ensure!(
        !dir.exists(),
        "volume {name:?} already exists at {}: an import only seeds a new volume",
        dir.display()
    );
    let config = || JjConfig {
        trunk: volume.trunk.clone(),
        ..JjConfig::default()
    };
    let seed = || -> anyhow::Result<Imported> {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        // Create the volume, then close it: git must be the only writer while
        // it fetches.
        drop(JjRepo::init(&dir, config()).context("creating the volume")?);
        let refspec = format!("+refs/heads/{branch}:refs/heads/{}", volume.trunk);
        let fetched = git_in(&dir.join("git"))
            .args(["fetch", "--quiet", "--no-tags", from, &refspec])
            .output()
            .context("running git (is it installed?)")?;
        anyhow::ensure!(
            fetched.status.success(),
            "git fetch of {branch:?} from {from:?} failed: {}",
            String::from_utf8_lossy(&fetched.stderr).trim()
        );
        // Opening adopts the branch git now holds as the volume's trunk.
        let repo = JjRepo::open(&dir, config()).context("opening the imported volume")?;
        Ok(Imported {
            trunk: repo.trunk()?.to_string(),
            commits: repo.trunk_log(usize::MAX)?.len(),
        })
    };
    seed().inspect_err(|_| {
        // Half a volume would make the next attempt refuse to run.
        let _ = std::fs::remove_dir_all(&dir);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nessie_repo::{Edit, EntryKind, RepoError, RepoPath, WorkspaceId};
    use std::io::Read as _;

    fn git(dir: &Path, args: &[&str]) {
        let out = git_in(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Carol",
                "-c",
                "user.email=carol@example.com",
            ])
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A source repository with two commits on `trunk`, or `None` without git.
    fn source(dir: &Path) -> Option<()> {
        if Command::new("git").arg("--version").output().is_err() {
            eprintln!("skipping: git is not on PATH");
            return None;
        }
        std::fs::create_dir_all(dir.join("docs")).expect("mkdir");
        git(dir, &["init", "--quiet", "--initial-branch=trunk"]);
        std::fs::write(dir.join("readme.md"), "one\n").expect("write");
        git(dir, &["add", "."]);
        git(dir, &["commit", "--quiet", "-m", "first"]);
        std::fs::write(dir.join("docs/guide.md"), "two\n").expect("write");
        git(dir, &["add", "."]);
        git(dir, &["commit", "--quiet", "-m", "second"]);
        Some(())
    }

    fn config(data_dir: &Path) -> Config {
        let text = format!(
            "data_dir = \"{}\"\n[sshd]\n[[volume]]\nname = \"notes\"\n",
            data_dir.display()
        );
        toml::from_str(&text).expect("the configuration parses")
    }

    #[test]
    fn an_import_brings_the_branch_and_its_history_in_as_the_trunk() {
        let dir = tempfile::tempdir().expect("a directory");
        let Some(()) = source(&dir.path().join("src")) else {
            return;
        };
        let cfg = config(&dir.path().join("data"));
        let from = dir.path().join("src").display().to_string();

        let imported = import(&cfg, "notes", &from, "trunk").expect("import");
        assert_eq!(
            imported.commits, 2,
            "the source's history, without the volume's first commit"
        );

        let repo = JjRepo::open(&cfg.volume_dir("notes"), JjConfig::default()).expect("open");
        assert_eq!(repo.trunk().expect("trunk").to_string(), imported.trunk);
        let log = repo.trunk_log(10).expect("log");
        let told: Vec<(&str, &str)> = log
            .iter()
            .map(|c| (c.author.as_str(), c.description.trim()))
            .collect();
        assert_eq!(told, [("Carol", "second"), ("Carol", "first")]);

        // A workspace opened on the imported trunk reads the files.
        let id = WorkspaceId::new("alice", "default").expect("id");
        repo.open_workspace(&id).expect("open");
        let path: RepoPath = "docs/guide.md".parse().expect("path");
        assert!(matches!(
            repo.entry(&id, &path).expect("entry").kind,
            EntryKind::File { size: 4, .. }
        ));
        let mut text = String::new();
        repo.read(&id, &path)
            .expect("read")
            .read_to_string(&mut text)
            .expect("utf-8");
        assert_eq!(text, "two\n");
    }

    #[test]
    fn an_import_refuses_an_existing_volume_an_unknown_one_and_cleans_up_a_failure() {
        let dir = tempfile::tempdir().expect("a directory");
        let Some(()) = source(&dir.path().join("src")) else {
            return;
        };
        let cfg = config(&dir.path().join("data"));
        let from = dir.path().join("src").display().to_string();

        let unknown = import(&cfg, "other", &from, "trunk").expect_err("no such volume");
        assert!(format!("{unknown:#}").contains("no [[volume]] named \"other\""));

        let failed = import(&cfg, "notes", &from, "no-such-branch").expect_err("no such branch");
        assert!(
            format!("{failed:#}").contains("no-such-branch"),
            "{failed:#}"
        );
        assert!(
            !cfg.volume_dir("notes").exists(),
            "a failed import leaves nothing behind"
        );

        import(&cfg, "notes", &from, "trunk").expect("import");
        let again = import(&cfg, "notes", &from, "trunk").expect_err("it exists now");
        assert!(format!("{again:#}").contains("already exists"));
        assert!(
            cfg.volume_dir("notes").exists(),
            "the refusal does not touch the volume"
        );
    }

    /// Regression: a submodule has no content in the volume, and one in the trunk
    /// made every listing of its directory fail, and every read of the tree.
    #[test]
    fn a_submodule_in_the_source_is_not_there() {
        let dir = tempfile::tempdir().expect("a directory");
        let src = dir.path().join("src");
        let Some(()) = source(&src) else {
            return;
        };
        let pointer = format!("160000,{},docs/lib", "9".repeat(40));
        git(&src, &["update-index", "--add", "--cacheinfo", &pointer]);
        git(&src, &["commit", "--quiet", "-m", "a submodule"]);
        let cfg = config(&dir.path().join("data"));
        import(&cfg, "notes", &src.display().to_string(), "trunk").expect("import");

        let repo = JjRepo::open(&cfg.volume_dir("notes"), JjConfig::default()).expect("open");
        let id = WorkspaceId::new("alice", "default").expect("id");
        let workspace = repo.open_workspace(&id).expect("open");
        let path = |path: &str| path.parse::<RepoPath>().expect("path");
        let names = |dir: &str| {
            let entries = repo.list(&id, &path(dir)).expect("a listing");
            Vec::from_iter(entries.into_iter().map(|entry| entry.name))
        };
        assert_eq!(names("docs"), ["guide.md"]);
        assert!(matches!(
            repo.entry(&id, &path("docs/lib")),
            Err(RepoError::NotFound(_))
        ));
        let all = repo.diff(None, &workspace.base).expect("a difference");
        let all = all.iter().filter(|delta| delta.now.is_some());
        assert_eq!(all.count(), 2, "the two files");

        // Its name can be used, and a change beside it leaves it alone.
        let write = |path| Edit::Write {
            path,
            contents: Box::new(&b"text"[..]),
            executable: false,
        };
        repo.apply(&id, vec![write(path("docs/new"))])
            .expect("write");
        assert_eq!(names("docs"), ["guide.md", "new"]);
        repo.apply(&id, vec![write(path("docs/lib/file"))])
            .expect("write");
        assert_eq!(names("docs/lib"), ["file"]);
    }
}
