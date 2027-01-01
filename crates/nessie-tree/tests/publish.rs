//! A published tree against the library's own snapshot of the same files.

use content_addressable::store::{MemoryStore, NodeStoreExt as _};
use content_addressable::structures::dir_tree::{DirNode, DirTreeError, Link, resolve, snapshot};
use nessie_repo::{Edit, EntryKind, LandOutcome, Repo, RepoPath, WorkspaceId};
use nessie_repo_mem::MemRepo;
use nessie_tree::{Error, Nodes, Trees, apply, diff, digest};
use std::io::{Cursor, Read};
use std::path::Path;
use tempfile::TempDir;

fn path(p: &str) -> RepoPath {
    p.parse().expect("valid path")
}

fn write(p: &str, contents: &[u8]) -> Edit {
    Edit::Write {
        path: path(p),
        contents: Box::new(Cursor::new(contents.to_vec())),
        executable: false,
    }
}

fn remove(p: &str) -> Edit {
    Edit::Remove { path: path(p) }
}

struct Volume {
    repo: MemRepo,
    id: WorkspaceId,
}

impl Volume {
    fn new() -> Self {
        let (repo, id) = (
            MemRepo::new(),
            WorkspaceId::new("alice", "laptop").expect("valid id"),
        );
        repo.open_workspace(&id).expect("open");
        Self { repo, id }
    }

    fn land(&self, edits: Vec<Edit>) {
        self.repo.apply(&self.id, edits).expect("apply");
        self.repo.finish(&self.id, "change").expect("finish");
        let trunk = self.repo.trunk().expect("trunk");
        let landed = self.repo.land(&self.id, &trunk).expect("land");
        assert!(matches!(landed, LandOutcome::Landed { .. }), "{landed:?}");
    }

    /// Write every file of the trunk to a directory on disk.
    fn export(&self, to: &Path) {
        let trunk = self.repo.trunk().expect("trunk");
        for delta in self.repo.diff(None, &trunk).expect("diff") {
            let at = to.join(delta.path.as_str());
            std::fs::create_dir_all(at.parent().expect("a parent")).expect("mkdir");
            match delta.now.expect("everything is there") {
                EntryKind::File { .. } => {
                    let mut data = Vec::new();
                    let mut file = self.repo.read_at(&trunk, &delta.path).expect("read_at");
                    file.read_to_end(&mut data).expect("read");
                    std::fs::write(&at, data).expect("write");
                }
                other => panic!("the export does not handle {other:?}"),
            }
        }
    }
}

/// The published root is the one the library gives the same files on a disk,
/// through a long run of small changes, and from nothing.
#[test]
fn a_published_tree_is_the_snapshot_of_the_same_files() {
    let volume = Volume::new();
    let (kept, mut seed) = (TempDir::new().expect("dir"), 7_u32);
    let trees = Trees::open(kept.path()).expect("open");
    let mut next = |below: u32| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (seed >> 16) % below
    };
    // Few names, so that files and directories often take each other's place.
    let mut roots = vec![trees.publish(&volume.repo).expect("publish").root];
    let names = ["a", "a.txt", "b", "a/b", "a/b/c", "b/c.txt", "b/a/a"];
    for step in 0..120 {
        let name = names[next(7) as usize];
        let at = path(name);
        // Clear what stands in the way, as a client would have to.
        let mut edits = Vec::new();
        let mut above = at.parent().filter(|p| !p.is_root());
        while let Some(dir) = above {
            if matches!(volume.repo.entry(&volume.id, &dir), Ok(e) if e.kind != EntryKind::Dir) {
                edits.push(remove(dir.as_str()));
            }
            above = dir.parent().filter(|p| !p.is_root());
        }
        let there = volume.repo.entry(&volume.id, &at).is_ok();
        if there {
            edits.push(remove(name));
        }
        if !there || next(3) > 0 {
            edits.push(write(name, format!("{step}").as_bytes()));
        }
        volume.land(edits);

        let published = trees.publish(&volume.repo).expect("publish");
        assert_eq!(published.commit, volume.repo.trunk().expect("trunk"));
        let disk = TempDir::new().expect("dir");
        volume.export(disk.path());
        let link = snapshot(&mut MemoryStore::new(), disk.path()).expect("snapshot");
        let expected =
            content_addressable::ContentAddressable::content_id(&link).expect("the root's id");
        assert_eq!(published.root, expected, "step {step}, {name}");

        // What differs between two roots, near or far, turns one into the other.
        roots.push(published.root);
        let other = roots[next(roots.len() as u32) as usize];
        let mut nodes = Nodes(trees.blobs());
        for (from, to) in [(other, published.root), (published.root, other)] {
            let changes = diff(&nodes, &from, &to).expect("diff");
            assert_eq!(apply(&mut nodes, Some(&from), &changes).expect("apply"), to);
        }

        if step % 40 == 39 {
            let fresh = TempDir::new().expect("dir");
            let again = Trees::open(fresh.path()).expect("open");
            assert_eq!(
                again.publish(&volume.repo).expect("publish"),
                published,
                "from nothing"
            );
        }
    }
}

#[test]
fn every_part_of_a_published_tree_can_be_fetched_and_checked() {
    let volume = Volume::new();
    let dir = TempDir::new().expect("dir");
    volume.land(vec![
        write("docs/plan.md", b"the plan"),
        Edit::Write {
            path: path("run.sh"),
            contents: Box::new(Cursor::new(b"#!/bin/sh".to_vec())),
            executable: true,
        },
        Edit::Symlink {
            path: path("link"),
            target: "docs/plan.md".to_owned(),
        },
    ]);
    let trees = Trees::open(dir.path()).expect("open");
    let published = trees.publish(&volume.repo).expect("publish");

    let nodes = Nodes(trees.blobs());
    let proof = resolve(&nodes, &published.root, "docs/plan.md").expect("resolve");
    let (id, size) = proof.verify(&published.root).expect("verify");
    assert_eq!(size, 8);
    let mut text = Vec::new();
    let mut blob = trees.blobs().get(&digest(id.digest_bytes())).expect("get");
    blob.read_to_end(&mut text).expect("read");
    assert_eq!(text, b"the plan");

    let script = resolve(&nodes, &published.root, "run.sh").expect("resolve");
    assert!(matches!(script.file, Link::File { exec: true, .. }));
    assert!(matches!(
        resolve(&nodes, &published.root, "link"),
        Err(DirTreeError::Symlink { .. })
    ));
}

#[test]
fn a_tree_survives_a_restart_and_is_not_built_twice() {
    let volume = Volume::new();
    let dir = TempDir::new().expect("dir");
    let empty = Trees::open(dir.path())
        .expect("open")
        .publish(&volume.repo)
        .expect("an empty volume has a tree");
    volume.land(vec![write("a.txt", b"a")]);

    let again = Trees::open(dir.path()).expect("open");
    assert_eq!(
        again.root_of(&empty.commit).expect("root_of"),
        Some(empty.root)
    );
    let trunk = volume.repo.trunk().expect("trunk");
    assert_eq!(again.root_of(&trunk).expect("root_of"), None);
    let first = again.publish(&volume.repo).expect("publish");
    // Nothing is left to do: the blobs are not even read.
    std::fs::remove_dir_all(dir.path().join("blobs")).expect("remove");
    assert_eq!(again.publish(&volume.repo).expect("publish"), first);
}

#[test]
fn removing_the_last_file_leaves_the_empty_tree() {
    let volume = Volume::new();
    let dir = TempDir::new().expect("dir");
    let trees = Trees::open(dir.path()).expect("open");
    let empty = trees.publish(&volume.repo).expect("publish").root;
    volume.land(vec![write("a/b/c.txt", b"c")]);
    assert_ne!(trees.publish(&volume.repo).expect("publish").root, empty);
    volume.land(vec![remove("a")]);
    assert_eq!(trees.publish(&volume.repo).expect("publish").root, empty);
}

/// Forty nodes that name each other ten times over describe 10^40 files. And a
/// tree can be deeper than a thread's stack.
#[test]
fn a_tree_that_describes_too_much_is_refused_and_not_listed() {
    let mut store = MemoryStore::new();
    let empty = apply(&mut store, None, &[]).expect("the empty tree");
    for (names, depth) in [(10, 40), (1, 100_000)] {
        let mut link = Link::Symlink {
            target: b"x".to_vec(),
        };
        for _ in 0..depth {
            let entries = (0..names).map(|n| (format!("{n}"), link.clone()));
            let node = DirNode::new(entries).expect("a node");
            let id = store.put_node(&node).expect("put");
            link = Link::Dir { id };
        }
        let root = store.put_node(&link).expect("put");
        let refused = diff(&store, &empty, &root);
        assert!(matches!(refused, Err(Error::TooLarge)), "{names} x {depth}");
    }
}
