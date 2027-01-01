//! The spool on disk: three parallel trees and one list.
//!
//! - `upper/<path>`: files and directories newer than the repository.
//! - `gone/<path>`: an empty file means "removed here, still in the repository".
//!   A marker at a directory's path covers everything under it.
//! - `meta/<path>`: what an `upper` file is besides a plain file: `l` for a
//!   symbolic link (the upper file holds the target), `x` for executable.
//!
//! Nothing here creates or follows a real symbolic link, and nothing reads a
//! permission bit, so the layout is the same on every platform and a path from
//! a client cannot leave the spool.

use crate::error::Error;
use nessie_repo::RepoPath;
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// What an `upper` file is. See the module documentation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Meta {
    Plain,
    Exec,
    Link,
}

/// What one tree holds at a path.
pub(crate) enum At {
    Missing,
    File(fs::Metadata),
    Dir,
    /// A file sits where one of the path's parent directories would be.
    Under,
}

/// One entry of a spool directory.
pub(crate) struct Child {
    pub(crate) path: RepoPath,
    pub(crate) md: fs::Metadata,
}

pub(crate) struct Spool {
    pub(crate) upper: PathBuf,
    pub(crate) gone: PathBuf,
    pub(crate) meta: PathBuf,
    /// Where a copy from the repository is built before it is moved into `upper`.
    pub(crate) scratch: PathBuf,
}

impl Spool {
    /// Create the spool under `root`, or take over the one already there.
    pub(crate) fn prepare(root: &Path) -> Result<Self, Error> {
        let spool = Self {
            upper: root.join("upper"),
            gone: root.join("gone"),
            meta: root.join("meta"),
            scratch: root.join("scratch"),
        };
        for tree in [&spool.upper, &spool.gone, &spool.meta] {
            fs::create_dir_all(tree)?;
        }
        // A copy that a crash interrupted never reached `upper`. Drop it.
        absent_is_fine(fs::remove_file(&spool.scratch))?;
        Ok(spool)
    }

    pub(crate) fn meta_of(&self, path: &RepoPath) -> Result<Meta, Error> {
        let At::File(_) = at(&self.meta, path)? else {
            return Ok(Meta::Plain);
        };
        Ok(match fs::read(fs_path(&self.meta, path)?)?.first() {
            Some(b'l') => Meta::Link,
            Some(b'x') => Meta::Exec,
            _ => Meta::Plain,
        })
    }

    /// The place in `upper` for a new file at `path`, with its directories made.
    /// The caller has checked that the parent is a directory in the merged view.
    pub(crate) fn upper_slot(&self, path: &RepoPath) -> Result<PathBuf, Error> {
        let slot = fs_path(&self.upper, path)?;
        if let Some(dir) = slot.parent() {
            fs::create_dir_all(dir)?;
        }
        Ok(slot)
    }

    pub(crate) fn remove_upper_file(&self, path: &RepoPath) -> Result<(), Error> {
        fs::remove_file(fs_path(&self.upper, path)?)?;
        unmark(&self.meta, path)
    }

    /// Move what `upper` holds at `from` to `to`. A file at `to` is replaced
    /// even when `upper` holds nothing at `from`: the name was renamed over.
    pub(crate) fn move_upper(&self, from: &RepoPath, to: &RepoPath) -> Result<(), Error> {
        unmark(&self.meta, to)?;
        if !relocate(&self.upper, from, to)? && matches!(at(&self.upper, to)?, At::File(_)) {
            fs::remove_file(fs_path(&self.upper, to)?)?;
        }
        relocate(&self.meta, from, to)?;
        prune(&self.meta, from);
        Ok(())
    }
}

fn absent_is_fine(result: std::io::Result<()>) -> Result<(), Error> {
    match result {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// One path component as a file name. `RepoPath` rules out `/`, `.` and `..`.
/// This rules out what only some platforms treat as more than a name, such as
/// `\` or a drive prefix.
fn component(name: &str) -> Result<&str, Error> {
    let mut parts = Path::new(name).components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(only)), None) if only == name => Ok(name),
        _ => Err(Error::Invalid(format!(
            "{name:?} cannot be a file name on this platform"
        ))),
    }
}

/// Where `path` lives in `tree`. This only builds the name. Use [`at`] first
/// to learn that no link or file stands in the way.
pub(crate) fn fs_path(tree: &Path, path: &RepoPath) -> Result<PathBuf, Error> {
    let mut out = tree.to_path_buf();
    for name in path.components() {
        out.push(component(name)?);
    }
    Ok(out)
}

/// What `tree` holds at `path`, looking at each component in turn and never
/// through a link: a link in the spool was not put there by a mount, and
/// following it could lead outside.
pub(crate) fn at(tree: &Path, path: &RepoPath) -> Result<At, Error> {
    let mut here = tree.to_path_buf();
    let mut names = path.components().peekable();
    while let Some(name) = names.next() {
        here.push(component(name)?);
        let md = match fs::symlink_metadata(&here) {
            Ok(md) => md,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(At::Missing),
            Err(e) => return Err(e.into()),
        };
        if md.is_dir() {
            continue;
        }
        if !md.is_file() {
            return Err(Error::Invalid(format!(
                "{path}: the spool holds something that is neither a file nor a directory"
            )));
        }
        return Ok(if names.peek().is_none() {
            At::File(md)
        } else {
            At::Under
        });
    }
    Ok(At::Dir)
}

/// The files and directories directly inside `dir`, ordered by name. The
/// caller has checked `dir` with [`at`]. A name the repository could not hold,
/// a link, or a device was not put here by a mount and is left out.
pub(crate) fn children(tree: &Path, dir: &RepoPath) -> Result<Vec<Child>, Error> {
    let mut out = Vec::new();
    let entries = match fs::read_dir(fs_path(tree, dir)?) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        let entry = entry?;
        let md = entry.metadata()?;
        let name = entry.file_name();
        let path = name.to_str().and_then(|name| dir.join(name).ok());
        if let Some(path) = path.filter(|_| md.is_dir() || md.is_file()) {
            out.push(Child { path, md });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// The paths that a mount with its spool at `root` wrote or removed and has not
/// flushed yet, without the names no volume takes. This only reads, so the
/// mount may be in use by another program.
///
/// # Errors
///
/// [`Error::Io`] if the spool cannot be read.
pub fn unflushed(root: &Path) -> Result<BTreeSet<RepoPath>, Error> {
    let mut found = BTreeSet::new();
    for tree in ["upper", "gone"].map(|tree| root.join(tree)) {
        let mut todo = vec![RepoPath::root()];
        while let Some(dir) = todo.pop() {
            let inside = match children(&tree, &dir) {
                // It was flushed a moment ago.
                Err(Error::Io(e)) if e.kind() == ErrorKind::NotFound => continue,
                inside => inside?,
            };
            for Child { path, md } in inside {
                if md.is_dir() {
                    todo.push(path);
                } else {
                    found.insert(path);
                }
            }
        }
    }
    let never = crate::ignored::built_in()?;
    let sent = |path: &RepoPath| {
        let matched = never.matched_path_or_any_parents(path.as_str(), false);
        !matched.is_ignore()
    };
    found.retain(sent);
    Ok(found)
}

/// Put a marker file at `path`, in place of whatever the tree held there.
pub(crate) fn mark(tree: &Path, path: &RepoPath, content: &[u8]) -> Result<(), Error> {
    let file = fs_path(tree, path)?;
    if matches!(at(tree, path)?, At::Dir) {
        fs::remove_dir_all(&file)?;
    }
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    Ok(fs::write(file, content)?)
}

/// Remove the marker at `path`, or every marker under it.
pub(crate) fn unmark(tree: &Path, path: &RepoPath) -> Result<(), Error> {
    match at(tree, path)? {
        At::File(_) => fs::remove_file(fs_path(tree, path)?)?,
        At::Dir if !path.is_root() => fs::remove_dir_all(fs_path(tree, path)?)?,
        _ => return Ok(()),
    }
    prune(tree, path);
    Ok(())
}

/// Remove the directories above `path` that are now empty, innermost first.
pub(crate) fn prune(tree: &Path, path: &RepoPath) {
    let mut above = path.parent();
    while let Some(dir) = above.filter(|dir| !dir.is_root()) {
        // The first directory that is not empty ends the walk.
        if !fs_path(tree, &dir).is_ok_and(|dir| fs::remove_dir(dir).is_ok()) {
            return;
        }
        above = dir.parent();
    }
}

/// Move what `tree` holds at `from` to `to`, over a file already there.
/// Returns whether there was anything to move.
fn relocate(tree: &Path, from: &RepoPath, to: &RepoPath) -> Result<bool, Error> {
    if matches!(at(tree, from)?, At::Missing | At::Under) {
        return Ok(false);
    }
    let target = fs_path(tree, to)?;
    if let Some(dir) = target.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::rename(fs_path(tree, from)?, target)?;
    Ok(true)
}
