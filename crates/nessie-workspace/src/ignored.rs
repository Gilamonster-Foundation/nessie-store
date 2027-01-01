//! Which files are never committed: desktop and editor debris by name, and
//! whatever a `.gitignore` in the merged view excludes.

use crate::spool::{self, Meta};
use crate::view::Found;
use crate::{Error, Mount};
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use nessie_repo::{EntryKind, RepoPath};
use std::collections::HashMap;
use std::fs;
use std::io::Read;

/// The names a volume never takes, as `.gitignore` patterns: Finder and
/// Spotlight droppings, NFS silly-renames, editor swap, backup and lock files,
/// and `4913`, the file vim creates to test a directory.
pub const NEVER_COMMITTED: &[&str] = &[
    ".DS_Store",
    "._*",
    ".Spotlight-V100",
    ".Trashes",
    ".fseventsd",
    ".TemporaryItems",
    ".apdisk",
    ".nfs*",
    "*.swp",
    "*.swx",
    "*~",
    "~$*",
    ".#*",
    "4913",
];

/// Patterns in `.gitignore` syntax, matched against paths relative to the
/// directory they apply to. A line that is not a valid pattern is skipped, as
/// git skips it.
fn parse<'a>(lines: impl Iterator<Item = &'a str>) -> Result<Gitignore, ignore::Error> {
    let mut builder = GitignoreBuilder::new("");
    for line in lines {
        let _ = builder.add_line(None, line);
    }
    builder.build()
}

pub(crate) fn built_in() -> Result<Gitignore, Error> {
    parse(NEVER_COMMITTED.iter().copied()).map_err(|e| Error::Invalid(e.to_string()))
}

/// The ignore rules as one flush sees them. Each `.gitignore` is read once.
//
// ponytail: nothing is kept between flushes, so every flush reads the
// `.gitignore` files above what it sends again. Cache them by the working
// copy's commit id if that shows up in a profile.
pub(crate) struct Ignores<'a> {
    mount: &'a Mount,
    files: HashMap<RepoPath, Option<Gitignore>>,
}

impl<'a> Ignores<'a> {
    pub(crate) fn new(mount: &'a Mount) -> Self {
        Self {
            mount,
            files: HashMap::new(),
        }
    }

    /// Whether the rules exclude `path`, by its own name or a parent's.
    ///
    /// The built-in names always exclude. After them the nearest `.gitignore`
    /// with an opinion decides, as in git.
    pub(crate) fn matches(&mut self, path: &RepoPath, is_dir: bool) -> Result<bool, Error> {
        let built_in = &self.mount.built_in;
        if built_in
            .matched_path_or_any_parents(path.as_str(), is_dir)
            .is_ignore()
        {
            return Ok(true);
        }
        let mut above = path.parent();
        while let Some(dir) = above {
            if !self.files.contains_key(&dir) {
                let rules = self.mount.gitignore(&dir)?;
                self.files.insert(dir.clone(), rules);
            }
            if let Some(Some(rules)) = self.files.get(&dir) {
                let skip = if dir.is_root() {
                    0
                } else {
                    dir.as_str().len() + 1
                };
                match rules.matched_path_or_any_parents(&path.as_str()[skip..], is_dir) {
                    Match::Ignore(_) => return Ok(true),
                    Match::Whitelist(_) => return Ok(false),
                    Match::None => {}
                }
            }
            above = dir.parent();
        }
        Ok(false)
    }
}

impl Mount {
    /// The rules of the `.gitignore` in `dir` of the merged view, if it has one.
    fn gitignore(&self, dir: &RepoPath) -> Result<Option<Gitignore>, Error> {
        let path = dir.join(".gitignore")?;
        let mut text = Vec::new();
        match self.look(&path)? {
            Some(Found::UpperFile { meta, .. }) if meta != Meta::Link => {
                text = fs::read(spool::fs_path(&self.spool.upper, &path)?)?;
            }
            Some(Found::Repo(EntryKind::File { .. })) => {
                let mut file = self.repo.read(&self.workspace, &path)?;
                file.read_to_end(&mut text)?;
            }
            _ => return Ok(None),
        }
        Ok(parse(String::from_utf8_lossy(&text).lines()).ok())
    }
}
