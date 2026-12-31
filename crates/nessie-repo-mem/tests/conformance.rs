//! The in-memory repository must pass every conformance suite: it is the check
//! that the contract and the suite agree with each other.

use nessie_repo::Repo;
use nessie_repo_conformance::Volumes;
use nessie_repo_mem::MemRepo;

struct Mem;

impl Volumes for Mem {
    fn create(&self) -> Box<dyn Repo> {
        Box::new(MemRepo::new())
    }

    /// Nothing is stored, so the same volume is the reopened volume.
    fn reopen(&self, repo: Box<dyn Repo>) -> Box<dyn Repo> {
        repo
    }
}

#[test]
fn mem_passes_full_conformance() {
    nessie_repo_conformance::run_all(&Mem);
}
