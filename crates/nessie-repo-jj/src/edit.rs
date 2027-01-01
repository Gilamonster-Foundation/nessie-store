//! Edits to a working copy's tree. Each one checks the tree as the edits
//! before it left it, then writes the tree it makes.

use crate::tree::{Node, jj_path, node_at};
use crate::volume::{Result, backend};
use futures::io::Cursor;
use jj_lib::backend::{CopyId, TreeValue};
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use nessie_repo::{Edit, RepoError, RepoPath};
use std::io::Read as _;

/// An edit with its content already read.
pub(crate) enum Staged {
    Write {
        path: RepoPath,
        data: Vec<u8>,
        executable: bool,
    },
    Symlink {
        path: RepoPath,
        target: String,
    },
    Remove {
        path: RepoPath,
    },
    Rename {
        from: RepoPath,
        to: RepoPath,
    },
}

/// Read an edit's content to its end.
///
/// ponytail: a written file is held in memory until its batch is applied.
/// Spool to a file when writes outgrow memory.
fn stage(edit: Edit) -> Result<Staged> {
    Ok(match edit {
        Edit::Write {
            path,
            mut contents,
            executable,
        } => {
            let mut data = Vec::new();
            contents.read_to_end(&mut data)?;
            Staged::Write {
                path,
                data,
                executable,
            }
        }
        Edit::Symlink { path, target } => Staged::Symlink { path, target },
        Edit::Remove { path } => Staged::Remove { path },
        Edit::Rename { from, to } => Staged::Rename { from, to },
    })
}

pub(crate) fn stage_all(edits: Vec<Edit>) -> Result<Vec<Staged>> {
    edits.into_iter().map(stage).collect()
}

fn refuse_root(path: &RepoPath, verb: &str) -> Result<()> {
    if path.is_root() {
        return Err(RepoError::InvalidPath(format!("the root cannot be {verb}")));
    }
    Ok(())
}

async fn is_dir(tree: &MergedTree, path: &RepoPath) -> Result<bool> {
    Ok(matches!(node_at(tree, path).await?, Some(Node::Dir)))
}

/// Refuse `path` if one of its parent directories is a file, a link or a
/// conflict.
pub(crate) async fn check_parents(tree: &MergedTree, path: &RepoPath) -> Result<()> {
    let mut parent = path.parent();
    while let Some(dir) = parent.filter(|dir| !dir.is_root()) {
        if matches!(node_at(tree, &dir).await?, Some(node) if !matches!(node, Node::Dir)) {
            return Err(RepoError::NotADirectory(dir));
        }
        parent = dir.parent();
    }
    Ok(())
}

/// Check that a file or link may be written at `path`.
async fn check_place(tree: &MergedTree, path: &RepoPath) -> Result<()> {
    refuse_root(path, "written")?;
    check_parents(tree, path).await?;
    if is_dir(tree, path).await? {
        return Err(RepoError::NotAFile(path.clone()));
    }
    Ok(())
}

/// Set `path` to `value` on every side of `tree`, which clears a conflict
/// there. `None` removes the path, a directory with everything under it.
pub(crate) async fn set(
    tree: MergedTree,
    path: &RepoPath,
    value: Option<TreeValue>,
) -> Result<MergedTree> {
    let mut builder = MergedTreeBuilder::new(tree);
    builder.set_or_remove(jj_path(path)?, value);
    builder.write_tree().await.map_err(backend)
}

/// Move what is at `from` to `to`, one side of the tree at a time: a
/// conflicted file or directory then moves with its conflict, each side
/// taking that side's content.
async fn move_entry(tree: &MergedTree, from: &RepoPath, to: &RepoPath) -> Result<MergedTree> {
    let (from, to) = (jj_path(from)?, jj_path(to)?);
    let store = tree.store();
    let mut sides = Vec::new();
    for side in tree.tree_ids().iter() {
        let side = MergedTree::resolved(store.clone(), side.clone());
        let value = side.path_value(&from).await.map_err(backend)?;
        let mut builder = MergedTreeBuilder::new(side);
        builder.set_or_remove(from.clone(), None);
        builder.set_or_remove(to.clone(), value.first().clone());
        let moved = builder.write_tree().await.map_err(backend)?;
        sides.push(moved.tree_ids().first().clone());
    }
    Ok(MergedTree::new(
        store.clone(),
        Merge::from_vec(sides),
        tree.labels().clone(),
    ))
}

async fn rename(tree: MergedTree, from: &RepoPath, to: &RepoPath) -> Result<MergedTree> {
    refuse_root(from, "renamed")?;
    refuse_root(to, "renamed onto")?;
    if to != from && to.starts_with(from) {
        return Err(RepoError::InvalidPath(format!(
            "{from} cannot be moved into itself"
        )));
    }
    let Some(moving) = node_at(&tree, from).await? else {
        return Err(RepoError::NotFound(from.clone()));
    };
    if from == to {
        return Ok(tree);
    }
    check_parents(&tree, to).await?;
    match node_at(&tree, to).await? {
        Some(Node::Dir) => return Err(RepoError::NotAFile(to.clone())),
        Some(_) if matches!(moving, Node::Dir) => {
            return Err(RepoError::NotADirectory(to.clone()));
        }
        _ => {}
    }
    move_entry(&tree, from, to).await
}

/// Apply `edits` in order.
pub(crate) async fn apply_all(mut tree: MergedTree, edits: Vec<Staged>) -> Result<MergedTree> {
    for edit in edits {
        tree = apply(tree, edit).await?;
    }
    // An edit over a conflicted path leaves that path the same on every
    // side. Resolving folds such sides away, so that a tree with no
    // conflict left is stored as a plain tree.
    tree.resolve().await.map_err(backend)
}

/// Apply one edit to `tree` and return the tree it makes.
async fn apply(tree: MergedTree, edit: Staged) -> Result<MergedTree> {
    let store = tree.store().clone();
    match edit {
        Staged::Write {
            path,
            data,
            executable,
        } => {
            check_place(&tree, &path).await?;
            let id = store
                .write_file(&jj_path(&path)?, &mut Cursor::new(data))
                .await
                .map_err(backend)?;
            let file = TreeValue::File {
                id,
                executable,
                copy_id: CopyId::placeholder(),
            };
            set(tree, &path, Some(file)).await
        }
        Staged::Symlink { path, target } => {
            check_place(&tree, &path).await?;
            let id = store
                .write_symlink(&jj_path(&path)?, &target)
                .await
                .map_err(backend)?;
            set(tree, &path, Some(TreeValue::Symlink(id))).await
        }
        Staged::Remove { path } => {
            refuse_root(&path, "removed")?;
            if node_at(&tree, &path).await?.is_none() {
                return Err(RepoError::NotFound(path));
            }
            set(tree, &path, None).await
        }
        Staged::Rename { from, to } => rename(tree, &from, &to).await,
    }
}
