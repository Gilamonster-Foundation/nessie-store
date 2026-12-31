//! The git-backed repository must pass every conformance suite, with volumes
//! that really are closed and opened again from disk.

mod common;

use common::TempDir;
use nessie_repo::Repo;
use nessie_repo_conformance::Volumes;
use nessie_repo_jj::{JjConfig, JjRepo};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// Hands out volumes under one temporary directory and remembers where each
/// open one lives, so that it can be opened again.
struct Jj {
    root: TempDir,
    /// Keyed by the address of the open repository.
    dirs: Mutex<HashMap<usize, PathBuf>>,
    created: Mutex<usize>,
}

fn address(repo: &dyn Repo) -> usize {
    std::ptr::from_ref(repo).cast::<()>() as usize
}

impl Jj {
    fn track(&self, repo: JjRepo, dir: PathBuf) -> Box<dyn Repo> {
        let repo: Box<dyn Repo> = Box::new(repo);
        let mut dirs = self.dirs.lock().expect("dirs lock");
        dirs.insert(address(repo.as_ref()), dir);
        repo
    }
}

impl Volumes for Jj {
    fn create(&self) -> Box<dyn Repo> {
        let mut created = self.created.lock().expect("created lock");
        *created += 1;
        let dir = self.root.path().join(format!("volume-{created}"));
        let repo = JjRepo::init(&dir, JjConfig::default()).expect("create a volume");
        self.track(repo, dir)
    }

    fn reopen(&self, repo: Box<dyn Repo>) -> Box<dyn Repo> {
        let known = self
            .dirs
            .lock()
            .expect("dirs lock")
            .remove(&address(repo.as_ref()));
        let dir = known.expect("the suite reopens a volume it was given");
        drop(repo);
        let repo = JjRepo::open(&dir, JjConfig::default()).expect("open the volume again");
        self.track(repo, dir)
    }
}

#[test]
fn jj_passes_full_conformance() {
    let volumes = Jj {
        root: TempDir::new("conformance"),
        dirs: Mutex::default(),
        created: Mutex::default(),
    };
    nessie_repo_conformance::run_all(&volumes);
}
