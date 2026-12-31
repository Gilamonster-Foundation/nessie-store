//! The values a [`Mount`](crate::Mount) takes and returns.

use std::time::{Duration, SystemTime};

/// What kind of thing a path is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A regular file. A conflicted path also shows as one, of length zero,
    /// until the merge loop or its owner settles it.
    File,
    /// A directory.
    Dir,
    /// A symbolic link. Links are stored and reported, never followed.
    Symlink,
}

/// The attributes of one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attrs {
    /// What is there.
    pub kind: Kind,
    /// Length in bytes. For a link, the length of its target. Zero for a directory.
    pub size: u64,
    /// When the content last changed, as far as the mount knows. See the crate
    /// documentation for what that is for a file the repository holds.
    pub mtime: SystemTime,
    /// Whether the file is executable. Always false for links and directories.
    pub executable: bool,
}

/// One name in a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// The name, one path component.
    pub name: String,
    /// What the name holds.
    pub attrs: Attrs,
}

/// How to open a file. The fields are the open flags of SFTP.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenFlags {
    /// Allow reads through the handle.
    pub read: bool,
    /// Allow writes through the handle.
    pub write: bool,
    /// Every write goes to the end of the file, whatever offset it names.
    /// Implies `write`.
    pub append: bool,
    /// Create the file if it does not exist. Needs `write` or `append`.
    pub create: bool,
    /// Empty the file on open. Needs `write` or `append`.
    pub truncate: bool,
    /// With `create`: fail if the file already exists.
    pub exclusive: bool,
}

/// The attributes [`Mount::set_attrs`](crate::Mount::set_attrs) changes. A
/// `None` leaves that attribute as it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SetAttrs {
    /// A new length: the file is cut, or extended with zeros.
    pub size: Option<u64>,
    /// A new modification time.
    pub mtime: Option<SystemTime>,
    /// A new executable bit.
    pub executable: Option<bool>,
}

/// An open file. Valid on the mount that returned it, until it is closed.
///
/// The number is public so a server can put it on the wire and take it back.
/// A number the mount never issued is refused, not trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Handle(pub u64);

/// The settings of one mount.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// How long a mount must go without a write before
    /// [`Mount::tick`](crate::Mount::tick) finishes the change.
    pub quiet: Duration,
    /// The modification time reported for every repository file the mount has
    /// not itself written. The repository stores no times, so the caller
    /// supplies one: the time the mount was created.
    pub epoch: SystemTime,
}

impl Options {
    /// The default quiet period, two minutes.
    pub const QUIET: Duration = Duration::from_secs(120);

    /// The defaults, for a mount created at `epoch`.
    #[must_use]
    pub fn new(epoch: SystemTime) -> Self {
        Self {
            quiet: Self::QUIET,
            epoch,
        }
    }
}
