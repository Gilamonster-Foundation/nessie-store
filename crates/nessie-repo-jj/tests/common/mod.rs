//! Helpers the test binaries share: a temporary directory, and a `git` command
//! that looks only where it is told.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct TempDir(PathBuf);

impl TempDir {
    /// A new, empty directory. `label` only helps a person reading a listing.
    pub fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is past 1970")
            .as_nanos();
        let name = format!("nessie-repo-jj-{label}-{}-{nanos}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).expect("create a temporary directory");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // A leftover directory is a nuisance, not a test failure.
        drop(std::fs::remove_dir_all(&self.0));
    }
}

/// A `git` command that reads only the repository at `dir`.
///
/// A git hook exports `GIT_DIR` and its relatives for the repository being
/// pushed. A child `git -C dir` follows them to that repository and not to
/// `dir`, so the tests failed when the pre-push hook ran them. Every `GIT_*`
/// variable is dropped, and the user's and the system's configuration are left
/// out for the same reason.
#[allow(dead_code)] // not every test binary runs git
pub fn git_in(dir: &Path) -> Command {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            git.env_remove(name);
        }
    }
    git.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(dir);
    git
}
