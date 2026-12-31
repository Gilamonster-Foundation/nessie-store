//! Reading a working copy's tree: what a path holds, a directory's entries, a
//! file's bytes, and where the conflicts are.

use crate::volume::{Result, Volume, backend};
use futures::{AsyncReadExt as _, StreamExt as _};
use jj_lib::backend::{FileId, MergedTreeValue, MergedTreeValueExt as _, SymlinkId, TreeValue};
use jj_lib::git_backend::GitBackend;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::{RepoPath as JjPath, RepoPathBuf};
use jj_lib::store::Store;
use nessie_repo::{Conflict, Entry, EntryKind, RepoError, RepoPath, WorkspaceId};
use std::collections::BTreeMap;
use std::io::{Cursor, Read};

/// What one path holds, before anything about it is read from the store.
pub(crate) enum Node {
    File {
        id: FileId,
        executable: bool,
    },
    Symlink(SymlinkId),
    Dir,
    /// Sides that do not combine. A file on one side against a directory on
    /// the other is one conflict at that path, as jj reports it.
    Conflict,
}

pub(crate) fn node(value: &MergedTreeValue) -> Result<Option<Node>> {
    if value.is_absent() {
        return Ok(None);
    }
    // True also for a directory whose sides differ further down: the conflict
    // is at the paths inside it, and the directory is still a directory.
    if value.is_tree() {
        return Ok(Some(Node::Dir));
    }
    Ok(Some(match value.as_normal() {
        Some(TreeValue::File { id, executable, .. }) => Node::File {
            id: id.clone(),
            executable: *executable,
        },
        Some(TreeValue::Symlink(id)) => Node::Symlink(id.clone()),
        Some(other) => {
            return Err(RepoError::Backend(format!(
                "a volume cannot hold {other:?}"
            )));
        }
        None => Node::Conflict,
    }))
}

pub(crate) fn jj_path(path: &RepoPath) -> Result<RepoPathBuf> {
    RepoPathBuf::from_internal_string(path.as_str()).map_err(backend)
}

pub(crate) async fn node_at(tree: &MergedTree, path: &RepoPath) -> Result<Option<Node>> {
    let value = tree.path_value(&jj_path(path)?).await.map_err(backend)?;
    node(&value)
}

/// The conflicted paths in `tree`, in the contract's path order.
pub(crate) async fn conflicts(tree: &MergedTree) -> Result<Vec<Conflict>> {
    let mut found = Vec::new();
    let mut stream = tree.conflicts();
    while let Some((path, value)) = stream.next().await {
        value.map_err(backend)?;
        let path = RepoPath::parse(path.as_internal_file_string())
            .map_err(|err| RepoError::Backend(err.to_string()))?;
        found.push(Conflict { path });
    }
    // jj walks directory by directory, the contract orders whole paths.
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

/// A lookup of a file's length from git's object header. It reads no content:
/// a loose object's header is its first bytes, a packed one's is in the pack
/// entry.
fn sizes(store: &Store) -> Result<impl Fn(&FileId) -> Result<u64>> {
    let git = store
        .backend_impl::<GitBackend>()
        .ok_or_else(|| RepoError::Backend("the volume is not stored in git".to_owned()))?
        .git_repo();
    Ok(move |id: &FileId| {
        let object = <[u8; 20]>::try_from(id.as_bytes())
            .map_err(|_| RepoError::Backend(format!("{id} is not a SHA-1 object id")))?;
        let header = git
            .find_header(object)
            .map_err(|err| RepoError::Backend(err.to_string()))?;
        Ok(header.size())
    })
}

async fn kind(
    store: &Store,
    path: &JjPath,
    node: Node,
    size_of: &impl Fn(&FileId) -> Result<u64>,
) -> Result<EntryKind> {
    Ok(match node {
        Node::File { id, executable } => EntryKind::File {
            size: size_of(&id)?,
            executable,
        },
        Node::Symlink(id) => EntryKind::Symlink {
            target: store.read_symlink(path, &id).await.map_err(backend)?,
        },
        Node::Dir => EntryKind::Dir,
        Node::Conflict => EntryKind::Conflict,
    })
}

impl Volume {
    pub(crate) async fn entry(&self, id: &WorkspaceId, path: &RepoPath) -> Result<Entry> {
        let tree = self.working_copy(id).await?.tree();
        let node = node_at(&tree, path)
            .await?
            .ok_or_else(|| RepoError::NotFound(path.clone()))?;
        let store = self.repo.store();
        Ok(Entry {
            name: path.name().unwrap_or_default().to_owned(),
            kind: kind(store, &jj_path(path)?, node, &sizes(store)?).await?,
        })
    }

    pub(crate) async fn list(&self, id: &WorkspaceId, dir: &RepoPath) -> Result<Vec<Entry>> {
        let tree = self.working_copy(id).await?.tree();
        let store = self.repo.store();
        let dir_path = jj_path(dir)?;
        let sides = tree.path_value(&dir_path).await.map_err(backend)?;
        match node(&sides)? {
            Some(Node::Dir) => {}
            Some(_) => return Err(RepoError::NotADirectory(dir.clone())),
            None => return Err(RepoError::NotFound(dir.clone())),
        }
        // Every name any side has, by name. With one side the values are the
        // answer. With several, each name is asked of the merged tree, which
        // may say it is gone.
        let mut values: BTreeMap<String, (RepoPathBuf, MergedTreeValue)> = BTreeMap::new();
        for side in sides.iter().flatten() {
            let TreeValue::Tree(tree_id) = side else {
                continue;
            };
            let side_tree = store
                .get_tree(dir_path.clone(), tree_id)
                .await
                .map_err(backend)?;
            for entry in side_tree.entries_non_recursive() {
                values.insert(
                    entry.name().as_internal_str().to_owned(),
                    (
                        dir_path.join(entry.name()),
                        Merge::normal(entry.value().clone()),
                    ),
                );
            }
        }
        let size_of = sizes(store)?;
        let mut entries = Vec::with_capacity(values.len());
        for (name, (path, mut value)) in values {
            if !sides.is_resolved() {
                value = tree.path_value(&path).await.map_err(backend)?;
            }
            if let Some(node) = node(&value)? {
                let kind = kind(store, &path, node, &size_of).await?;
                entries.push(Entry { name, kind });
            }
        }
        Ok(entries)
    }

    pub(crate) async fn read(
        &self,
        id: &WorkspaceId,
        path: &RepoPath,
    ) -> Result<Box<dyn Read + Send>> {
        let tree = self.working_copy(id).await?.tree();
        let file = match node_at(&tree, path).await? {
            Some(Node::File { id, .. }) => id,
            Some(Node::Conflict) => return Err(RepoError::Conflicted(path.clone())),
            Some(Node::Symlink(_) | Node::Dir) => return Err(RepoError::NotAFile(path.clone())),
            None => return Err(RepoError::NotFound(path.clone())),
        };
        // ponytail: the whole file is held in memory. That makes the reader a
        // snapshot that outlives a later garbage collection. Stream from the
        // object store when files outgrow memory.
        let mut data = Vec::new();
        let store = self.repo.store();
        let mut reader = store
            .read_file(&jj_path(path)?, &file)
            .await
            .map_err(backend)?;
        reader.read_to_end(&mut data).await.map_err(backend)?;
        Ok(Box::new(Cursor::new(data)))
    }
}
