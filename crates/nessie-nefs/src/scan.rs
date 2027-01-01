//! Finding what the user changed.

use crate::Error;
use crate::files::{Files, Found, age};
use crate::state::{LOCAL, is_local};
use content_addressable::structures::dir_tree::Link;
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use nessie_repo::RepoPath;
use nessie_workspace::NEVER_COMMITTED;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

/// What a look at the folder found.
#[derive(Default)]
pub(crate) struct Scan {
    /// What differs from what was there: a file or a link, or nothing any more.
    pub(crate) changes: Vec<(RepoPath, Option<Link>)>,
    /// Paths that changed a moment ago. They may still be being written, so
    /// they wait for a later pass.
    pub(crate) unsettled: BTreeSet<String>,
    /// What cannot be part of a volume, or could not be read, and why.
    pub(crate) left_out: BTreeMap<String, String>,
}

/// Compare the folder with `known`, the files it held before.
///
/// Files that the ignore rules exclude are not new files. One that is in the
/// volume already, or in `also`, is looked at whatever the rules say, as git
/// does.
///
/// A file counts as gone only if the disk says that it is not there. One that
/// cannot be read is left as it was.
pub(crate) fn scan(
    files: &mut Files,
    known: &BTreeMap<String, Link>,
    also: &BTreeSet<String>,
    quiet: Duration,
) -> Result<Scan, Error> {
    let mut found = Scan::default();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    files.forget_names();
    for path in walk(&files.top, &mut found)? {
        look(files, known, &path, quiet, &mut found);
        seen.insert(path.as_str().to_owned());
    }
    for name in known.keys().chain(also) {
        if seen.contains(name) || is_local(name) {
            continue;
        }
        let path: RepoPath = name.parse().map_err(nessie_tree::Error::from)?;
        // `a/b` is gone when `a` is a file or a link now, even if something
        // can be found through the link.
        let mut above = path.parent();
        let mut replaced = false;
        while let Some(dir) = above {
            replaced |= seen.contains(dir.as_str());
            above = dir.parent();
        }
        if !replaced && files.is_exactly(&path) {
            look(files, known, &path, quiet, &mut found);
        } else if known.contains_key(name) {
            gone(files, path, quiet, &mut found);
        }
    }
    Ok(found)
}

/// Every file and link of the folder that the ignore rules let through.
fn walk(top: &Path, found: &mut Scan) -> Result<Vec<RepoPath>, Error> {
    let bad = |e: ignore::Error| Error::Invalid(e.to_string());
    let mut never = OverrideBuilder::new(top);
    for pattern in NEVER_COMMITTED {
        never.add(&format!("!{pattern}")).map_err(bad)?;
    }
    never.add(&format!("!/{LOCAL}")).map_err(bad)?;
    let mut walker = WalkBuilder::new(top);
    // Only the `.gitignore` files of the folder itself count: a volume must not
    // look different to two people because of how they set up git.
    walker
        .standard_filters(false)
        .git_ignore(true)
        .require_git(false)
        .overrides(never.build().map_err(bad)?)
        .filter_entry(|entry| {
            // Another repository inside the folder is not part of the volume.
            entry.depth() == 0
                || RepoPath::root()
                    .join(&entry.file_name().to_string_lossy())
                    .is_ok()
        });
    let mut paths = Vec::new();
    for entry in walker.build() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                found.left_out.insert(String::new(), e.to_string());
                continue;
            }
        };
        let kind = entry.file_type();
        if kind.is_none_or(|kind| kind.is_dir()) {
            continue;
        }
        let inside = entry.path().strip_prefix(top).unwrap_or(entry.path());
        let name = inside.to_string_lossy();
        match inside.to_str().and_then(|name| name.parse().ok()) {
            Some(path) if deep(&path) => {
                let why = "it lies under too many directories";
                found.left_out.insert(name.into_owned(), why.into());
            }
            Some(path) => paths.push(path),
            None => drop(
                found
                    .left_out
                    .insert(name.into_owned(), "no volume can hold this name".into()),
            ),
        }
    }
    Ok(paths)
}

fn deep(path: &RepoPath) -> bool {
    path.components().count() > nessie_tree::MAX_DEPTH
}

fn look(
    files: &mut Files,
    known: &BTreeMap<String, Link>,
    path: &RepoPath,
    quiet: Duration,
    found: &mut Scan,
) {
    let name = path.as_str().to_owned();
    match files.look(path) {
        Ok(Found::Here(link, _)) if known.get(&name) == Some(&link) => {}
        Ok(Found::Here(_, age)) if age < quiet => drop(found.unsettled.insert(name)),
        Ok(Found::Here(link, _)) => found.changes.push((path.clone(), Some(link))),
        // A directory where a file was: its files are found on their own.
        Ok(Found::Nothing | Found::Other) if known.contains_key(&name) => {
            gone(files, path.clone(), quiet, found);
        }
        Ok(Found::Nothing) => {}
        Ok(Found::Other) => {
            let why = "neither a file nor a link";
            found.left_out.insert(name, why.to_owned());
        }
        Err(e) => drop(found.left_out.insert(name, e.to_string())),
    }
}

/// Note that nothing is at `path` any more. A program that replaces a file by
/// removing it first is given the time to finish.
fn gone(files: &Files, path: RepoPath, quiet: Duration, found: &mut Scan) {
    let mut above = path.parent();
    while let Some(dir) = above {
        match std::fs::symlink_metadata(files.at(&dir)) {
            Ok(meta) if age(&meta) < quiet => {
                found.unsettled.insert(path.as_str().to_owned());
                return;
            }
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => above = dir.parent(),
            Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => above = dir.parent(),
            Err(e) => {
                found
                    .left_out
                    .insert(path.as_str().to_owned(), e.to_string());
                return;
            }
        }
    }
    found.changes.push((path, None));
}
