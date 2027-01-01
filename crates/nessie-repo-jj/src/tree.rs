//! Reading a working copy's tree: what a path holds, a directory's entries, a
//! file's bytes, where the conflicts are, and what each side of one holds.

use crate::volume::{Result, Volume, backend};
use futures::{AsyncReadExt as _, StreamExt as _};
use jj_lib::backend::{
    BackendError, CommitId, FileId, MergedTreeValue, MergedTreeValueExt as _, SymlinkId, TreeValue,
};
use jj_lib::git_backend::GitBackend;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::{RepoPath as JjPath, RepoPathBuf};
use jj_lib::store::Store;
use nessie_repo::{
    self as api, Conflict, Delta, Entry, EntryKind, RepoError, RepoPath, Side, Sides, WorkspaceId,
};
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
        // An import can bring one in. It names a commit of another repository,
        // and the volume has nothing of it to show.
        Some(TreeValue::GitSubmodule(_)) => return Ok(None),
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

/// A conflict as its base, the trunk's side and the incoming side, in that
/// order, or `None` if it does not come down to those three.
///
/// `trunk` is what the trunk holds at the path. The sides are told apart by
/// it, not by where jj happens to keep them in the merge.
pub(crate) fn three_sides(
    value: &MergedTreeValue,
    trunk: &Option<TreeValue>,
) -> Option<[Option<TreeValue>; 3]> {
    if value.num_sides() != 2 {
        return None;
    }
    let (first, second) = (value.get_add(0)?, value.get_add(1)?);
    let incoming = match (first == trunk, second == trunk) {
        (true, false) => second,
        (false, true) => first,
        _ => return None,
    };
    let sides = [value.get_remove(0)?, trunk, incoming];
    let storable = |side: &Option<TreeValue>| {
        matches!(
            side,
            None | Some(TreeValue::File { .. } | TreeValue::Symlink(_) | TreeValue::Tree(_))
        )
    };
    sides
        .iter()
        .all(|side| storable(side))
        .then(|| sides.map(Clone::clone))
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

/// What one side of a conflict holds at `path`, or `None` for nothing.
async fn side_kind(
    store: &Store,
    path: &JjPath,
    side: Option<TreeValue>,
    size_of: &impl Fn(&FileId) -> Result<u64>,
) -> Result<Option<EntryKind>> {
    match node(&Merge::resolved(side))? {
        Some(node) => Ok(Some(kind(store, path, node, size_of).await?)),
        None => Ok(None),
    }
}

impl Volume {
    /// The conflicts in `tree`, in the contract's path order. `base` is the
    /// trunk commit the workspace sits on, which is where the trunk's side of
    /// each conflict is read from.
    pub(crate) async fn conflicts(
        &self,
        tree: &MergedTree,
        base: &CommitId,
    ) -> Result<Vec<Conflict>> {
        let mut values = Vec::new();
        let mut stream = tree.conflicts();
        while let Some((path, value)) = stream.next().await {
            values.push((path, value.map_err(backend)?));
        }
        if values.is_empty() {
            return Ok(Vec::new());
        }
        let store = self.repo.store();
        let trunk = store.get_commit_async(base).await.map_err(backend)?.tree();
        let size_of = sizes(store)?;
        let mut found = Vec::with_capacity(values.len());
        for (jj_path, value) in values {
            let at_trunk = trunk.path_value(&jj_path).await.map_err(backend)?;
            let mut sides = None;
            if let Some([base, trunk, incoming]) =
                at_trunk.as_resolved().and_then(|t| three_sides(&value, t))
            {
                sides = Some(Sides {
                    base: side_kind(store, &jj_path, base, &size_of).await?,
                    trunk: side_kind(store, &jj_path, trunk, &size_of).await?,
                    incoming: side_kind(store, &jj_path, incoming, &size_of).await?,
                });
            }
            let path = RepoPath::parse(jj_path.as_internal_file_string())
                .map_err(|err| RepoError::Backend(err.to_string()))?;
            found.push(Conflict { path, sides });
        }
        // jj walks directory by directory, the contract orders whole paths.
        found.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(found)
    }

    /// The tree of any commit the volume holds.
    pub(crate) async fn tree_of(&self, id: &api::CommitId) -> Result<MergedTree> {
        let store = self.repo.store();
        let commit = CommitId::from_bytes(id.as_bytes());
        // jj's own root commit is no commit of the volume's.
        if commit == *store.root_commit_id() {
            return Err(RepoError::UnknownCommit(id.clone()));
        }
        match store.get_commit_async(&commit).await {
            Ok(commit) => Ok(commit.tree()),
            Err(BackendError::ObjectNotFound { .. } | BackendError::InvalidHashLength { .. }) => {
                Err(RepoError::UnknownCommit(id.clone()))
            }
            Err(err) => Err(backend(err)),
        }
    }

    pub(crate) async fn diff(
        &self,
        from: Option<&api::CommitId>,
        to: &api::CommitId,
    ) -> Result<Vec<Delta>> {
        let store = self.repo.store();
        let to = self.tree_of(to).await?;
        let from = match from {
            Some(from) => self.tree_of(from).await?,
            None => store.empty_merged_tree(),
        };
        let size_of = sizes(store)?;
        let mut deltas = Vec::new();
        let mut stream = from.diff(&to, &EverythingMatcher);
        while let Some(entry) = stream.next().await {
            let after = entry.values.map_err(backend)?.after;
            let now = match node(&after)? {
                // A directory in a file's place reports its own files.
                None | Some(Node::Dir) => None,
                Some(node) => Some(kind(store, &entry.path, node, &size_of).await?),
            };
            let path = RepoPath::parse(entry.path.as_internal_file_string())
                .map_err(|err| RepoError::Backend(err.to_string()))?;
            deltas.push(Delta { path, now });
        }
        // jj walks directory by directory, the contract orders whole paths.
        deltas.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(deltas)
    }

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
        self.read_in(&self.working_copy(id).await?.tree(), path)
            .await
    }

    pub(crate) async fn read_at(
        &self,
        commit: &api::CommitId,
        path: &RepoPath,
    ) -> Result<Box<dyn Read + Send>> {
        self.read_in(&self.tree_of(commit).await?, path).await
    }

    async fn read_in(&self, tree: &MergedTree, path: &RepoPath) -> Result<Box<dyn Read + Send>> {
        let file = match node_at(tree, path).await? {
            Some(Node::File { id, .. }) => id,
            Some(Node::Conflict) => return Err(RepoError::Conflicted(path.clone())),
            Some(Node::Symlink(_) | Node::Dir) => return Err(RepoError::NotAFile(path.clone())),
            None => return Err(RepoError::NotFound(path.clone())),
        };
        self.file(&jj_path(path)?, &file).await
    }

    pub(crate) async fn read_side(
        &self,
        id: &WorkspaceId,
        path: &RepoPath,
        side: Side,
    ) -> Result<Box<dyn Read + Send>> {
        let (tree, trunk) = self.trees(id).await?;
        let jj_path = jj_path(path)?;
        let value = tree.path_value(&jj_path).await.map_err(backend)?;
        let not_found = || RepoError::NotFound(path.clone());
        if !matches!(node(&value)?, Some(Node::Conflict)) {
            return Err(not_found());
        }
        let at_trunk = trunk.path_value(&jj_path).await.map_err(backend)?;
        let [base, trunk, incoming] = at_trunk
            .as_resolved()
            .and_then(|trunk| three_sides(&value, trunk))
            .ok_or_else(not_found)?;
        let held = match side {
            Side::Base => base,
            Side::Trunk => trunk,
            Side::Incoming => incoming,
        };
        match held {
            Some(TreeValue::File { id, .. }) => self.file(&jj_path, &id).await,
            Some(_) => Err(RepoError::NotAFile(path.clone())),
            None => Err(not_found()),
        }
    }

    async fn file(&self, path: &JjPath, id: &FileId) -> Result<Box<dyn Read + Send>> {
        // ponytail: the whole file is held in memory. That makes the reader a
        // snapshot that outlives a later garbage collection. Stream from the
        // object store when files outgrow memory.
        let mut data = Vec::new();
        let store = self.repo.store();
        let mut reader = store.read_file(path, id).await.map_err(backend)?;
        reader.read_to_end(&mut data).await.map_err(backend)?;
        Ok(Box::new(Cursor::new(data)))
    }
}
