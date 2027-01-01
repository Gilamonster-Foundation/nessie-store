//! Mount values to SFTP values: attributes one way, errors to status codes the other.

use nessie_workspace::{Attrs, Error, Kind, SetAttrs};
use russh_sftp::protocol::{File, FileAttributes, FileMode, Status, StatusCode};
use russh_sftp::server::StatusReply;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::error;

/// The numeric owner and group of everything. The login's own name is sent
/// beside it for listings. One fixed number for all means every client sees
/// itself as the owner, whatever its local account is.
const OWNER: u32 = 1000;

/// The executable bit of a regular file is the owner's execute bit.
const OWNER_EXEC: u32 = 0o100;

/// The attributes of one path, as SFTP sends them.
pub(crate) fn wire(attrs: &Attrs, login: &str) -> FileAttributes {
    let (kind, mode) = match attrs.kind {
        Kind::File if attrs.executable => (FileMode::REG, 0o755),
        Kind::File => (FileMode::REG, 0o644),
        Kind::Dir => (FileMode::DIR, 0o755),
        Kind::Symlink => (FileMode::LNK, 0o777),
    };
    // SFTP version 3 carries seconds in 32 bits. A time outside that range
    // is clamped, not wrapped.
    let seconds = attrs.mtime.duration_since(UNIX_EPOCH).map_or(0, |since| {
        u32::try_from(since.as_secs()).unwrap_or(u32::MAX)
    });
    FileAttributes {
        size: Some(attrs.size),
        uid: Some(OWNER),
        user: Some(login.to_owned()),
        gid: Some(OWNER),
        group: Some(login.to_owned()),
        permissions: Some(kind.bits() | mode),
        atime: Some(seconds),
        mtime: Some(seconds),
    }
}

/// One name in a listing. `File::new` writes the display line that `ls -l`
/// prints, and starts it with `-` for everything that is not a directory.
pub(crate) fn listed(name: String, attrs: FileAttributes) -> File {
    let link = attrs.is_symlink();
    let mut file = File::new(name, attrs);
    if link {
        file.longname.replace_range(..1, "l");
    }
    file
}

/// The attributes of a directory the server makes up: `/`, and a volume in
/// the listing of `/`.
pub(crate) fn directory(mtime: SystemTime, login: &str) -> FileAttributes {
    let attrs = Attrs {
        kind: Kind::Dir,
        size: 0,
        mtime,
        executable: false,
    };
    wire(&attrs, login)
}

/// What a `setstat` asks a mount to change. Owner and group are dropped:
/// every file already belongs to whoever is looking. Of the permission bits
/// only the owner's execute bit means anything here.
pub(crate) fn changes(attrs: &FileAttributes) -> SetAttrs {
    SetAttrs {
        size: attrs.size,
        mtime: attrs
            .mtime
            .map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds.into())),
        executable: attrs.permissions.map(|mode| mode & OWNER_EXEC != 0),
    }
}

/// Whether the permissions sent with a request ask for an executable file.
pub(crate) fn wants_executable(attrs: &FileAttributes) -> bool {
    attrs.permissions.is_some_and(|mode| mode & OWNER_EXEC != 0)
}

/// A reply that says the request worked.
pub(crate) fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "Ok".to_owned(),
        language_tag: "en-US".to_owned(),
    }
}

/// The status a client gets for a mount error.
///
/// The client's own mistakes come back with the mount's message, which names
/// only the path the client sent. A failure of the spool or the repository
/// is logged in full and the client is told only that it failed: the detail
/// can hold local paths.
pub(crate) fn status(error: Error) -> StatusReply {
    match error {
        Error::NotFound(_) => StatusCode::NoSuchFile.into(),
        Error::Exists(_)
        | Error::NotEmpty(_)
        | Error::IsADirectory(_)
        | Error::NotADirectory(_)
        | Error::Invalid(_)
        | Error::Conflicted(_) => StatusCode::Failure.with_message(error.to_string()),
        other => {
            error!(error = %other, "a mount failed");
            StatusCode::Failure.with_message("the server could not complete the request")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nessie_repo::{RepoError, RepoPath};

    fn attrs(kind: Kind, executable: bool) -> Attrs {
        Attrs {
            kind,
            size: 7,
            mtime: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            executable,
        }
    }

    #[test]
    fn modes_follow_the_kind_and_the_executable_bit() {
        let mode = |kind, x| wire(&attrs(kind, x), "alice").permissions;
        assert_eq!(mode(Kind::File, false), Some(0o100_644));
        assert_eq!(mode(Kind::File, true), Some(0o100_755));
        assert_eq!(mode(Kind::Dir, false), Some(0o040_755));
        assert_eq!(mode(Kind::Symlink, false), Some(0o120_777));
    }

    #[test]
    fn everything_belongs_to_the_login() {
        let wire = wire(&attrs(Kind::File, false), "alice");
        assert_eq!((wire.uid, wire.gid), (Some(1000), Some(1000)));
        assert_eq!(wire.user.as_deref(), Some("alice"));
        assert_eq!(wire.group.as_deref(), Some("alice"));
        assert_eq!((wire.size, wire.mtime), (Some(7), Some(1_700_000_000)));
    }

    #[test]
    fn a_time_before_1970_or_after_2106_is_clamped() {
        let at = |mtime| {
            let attrs = Attrs {
                mtime,
                ..attrs(Kind::File, false)
            };
            wire(&attrs, "alice").mtime
        };
        assert_eq!(at(UNIX_EPOCH - Duration::from_secs(5)), Some(0));
        assert_eq!(
            at(UNIX_EPOCH + Duration::from_secs(1 << 40)),
            Some(u32::MAX)
        );
    }

    #[test]
    fn setstat_keeps_size_time_and_the_owner_execute_bit() {
        let sent = FileAttributes {
            size: Some(3),
            uid: Some(0),
            gid: Some(0),
            permissions: Some(0o744),
            mtime: Some(60),
            ..FileAttributes::empty()
        };
        let want = changes(&sent);
        assert_eq!(want.size, Some(3));
        assert_eq!(want.mtime, Some(UNIX_EPOCH + Duration::from_secs(60)));
        assert_eq!(want.executable, Some(true));

        let chmod = FileAttributes {
            permissions: Some(0o644),
            ..FileAttributes::empty()
        };
        assert_eq!(changes(&chmod).executable, Some(false));
        assert_eq!(changes(&FileAttributes::empty()), SetAttrs::default());
    }

    #[test]
    fn errors_map_to_status_codes() {
        let path: RepoPath = "a/b".parse().expect("a path");
        let code = |error| status(error).status_code;
        assert_eq!(code(Error::NotFound(path.clone())), StatusCode::NoSuchFile);
        assert_eq!(code(Error::Exists(path.clone())), StatusCode::Failure);
        assert_eq!(code(Error::Invalid("no".into())), StatusCode::Failure);

        let conflicted = status(Error::Conflicted(path));
        assert_eq!(conflicted.status_code, StatusCode::Failure);
        assert!(
            conflicted
                .error_message
                .expect("a message")
                .contains("conflicted")
        );
    }

    #[test]
    fn a_server_side_failure_tells_the_client_nothing() {
        let io = std::io::Error::other("/srv/data/spool/vol/alice: disk full");
        let backend = Error::Repo(RepoError::Backend("store at /srv/data is gone".into()));
        for error in [Error::Io(io), backend] {
            let reply = status(error);
            assert_eq!(reply.status_code, StatusCode::Failure);
            assert!(!reply.error_message.expect("a message").contains("/srv"));
        }
    }
}
