//! The files of the folder: what is at a path, without trusting that it is what
//! was there before.

use crate::Error;
use crate::state::{self, LOCAL};
use content_addressable::RawContentId;
use content_addressable::structures::dir_tree::Link;
use nessie_backend_core::{DigestAlgo, DigestHasher};
use nessie_repo::RepoPath;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A file younger than this is read again next time. Two writes within one tick
/// of the disk's clock look the same from outside.
const YOUNG: Duration = Duration::from_secs(2);

/// What a file looks like from outside. Any write changes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Look {
    size: u64,
    mode: u32,
    inode: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Look {
    fn of(meta: &Metadata) -> Self {
        Self {
            size: meta.size(),
            mode: meta.mode(),
            inode: meta.ino(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

/// How long ago anything about the file changed, its name included.
pub(crate) fn age(meta: &Metadata) -> Duration {
    let changed = Duration::new(
        meta.ctime().try_into().unwrap_or(0),
        meta.ctime_nsec().try_into().unwrap_or(0),
    );
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().saturating_sub(changed)
}

/// The folder, and the ids of the files read so far.
pub(crate) struct Files {
    pub(crate) top: PathBuf,
    /// Only saves reading a file again. Losing it costs time and nothing else.
    known: HashMap<String, (Look, Link)>,
    changed: bool,
    /// The names in each directory looked at, for [`Files::is_exactly`].
    names: HashMap<PathBuf, HashSet<OsString>>,
}

/// What is at a path.
pub(crate) enum Found {
    Nothing,
    /// And how long ago anything about it changed.
    Here(Link, Duration),
    /// A directory, or something no volume holds, such as a socket.
    Other,
}

impl Files {
    pub(crate) fn open(top: &Path) -> Self {
        Self {
            top: top.to_owned(),
            known: state::load(&top.join(LOCAL).join("index.json")).unwrap_or_default(),
            changed: false,
            names: HashMap::new(),
        }
    }

    /// Keep what was learned, about the files in `tracked`.
    pub(crate) fn save(&mut self, tracked: &BTreeSet<&str>) -> Result<(), Error> {
        let before = self.known.len();
        self.known.retain(|path, _| tracked.contains(path.as_str()));
        if self.changed || self.known.len() != before {
            state::save(&self.top.join(LOCAL).join("index.json"), &self.known)?;
            self.changed = false;
        }
        Ok(())
    }

    pub(crate) fn at(&self, path: &RepoPath) -> PathBuf {
        self.top.join(path.as_str())
    }

    /// What is at `path` now. The file is read only if it looks different from
    /// the last time.
    pub(crate) fn look(&mut self, path: &RepoPath) -> io::Result<Found> {
        let at = self.at(path);
        let meta = match fs::symlink_metadata(&at) {
            Ok(meta) => meta,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(Found::Nothing);
            }
            Err(e) => return Err(e),
        };
        if meta.is_symlink() {
            let target = fs::read_link(&at)?.into_os_string().into_vec();
            return Ok(Found::Here(Link::Symlink { target }, age(&meta)));
        }
        if !meta.is_file() {
            return Ok(Found::Other);
        }
        let look = Look::of(&meta);
        if let Some((known, link)) = self.known.get(path.as_str())
            && *known == look
        {
            return Ok(Found::Here(link.clone(), age(&meta)));
        }
        let mut hasher = DigestHasher::new(DigestAlgo::Blake3);
        let size = io::copy(&mut File::open(&at)?, &mut hasher)?;
        let hash = hasher.finalize().as_bytes().try_into();
        let link = file_link(hash.expect("BLAKE3 is 32 bytes"), size, meta.mode());
        // Only if it did not change while it was read, and is old enough for
        // the next write to show.
        if age(&meta) > YOUNG && Look::of(&fs::symlink_metadata(&at)?) == look {
            self.known
                .insert(path.as_str().to_owned(), (look, link.clone()));
            self.changed = true;
        }
        Ok(Found::Here(link, age(&meta)))
    }

    /// Whether the directory lists this very name. A disk that ignores case
    /// finds `readme` when asked for `README`, and they are two files of a
    /// volume.
    pub(crate) fn is_exactly(&mut self, path: &RepoPath) -> bool {
        let at = self.at(path);
        let (Some(dir), Some(name)) = (at.parent(), at.file_name()) else {
            return false;
        };
        let names = self.names.entry(dir.to_owned()).or_insert_with(|| {
            let listed = fs::read_dir(dir).into_iter().flatten().flatten();
            listed.map(|entry| entry.file_name()).collect()
        });
        names.contains(name)
    }

    /// Whether a file or a link is at `path` under this very name.
    pub(crate) fn has_file(&mut self, path: &RepoPath) -> bool {
        let file = |meta: Metadata| meta.is_file() || meta.is_symlink();
        fs::symlink_metadata(self.at(path)).is_ok_and(file) && self.is_exactly(path)
    }

    /// Forget the listings, because the folder is about to change.
    pub(crate) fn forget_names(&mut self) {
        self.names.clear();
    }
}

pub(crate) fn file_link(hash: [u8; 32], size: u64, mode: u32) -> Link {
    Link::File {
        id: RawContentId::from_blake3_digest(hash),
        size,
        also: BTreeSet::new(),
        exec: mode & 0o100 != 0,
    }
}
