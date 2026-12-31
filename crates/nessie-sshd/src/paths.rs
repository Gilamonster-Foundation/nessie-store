//! Client paths: normalizing them, and mapping them to a volume and a path in it.

use nessie_repo::RepoPath;

/// The components of a client path, with `.`, empty components and `..`
/// resolved. The path is taken from `/` whether or not it starts with one,
/// and a `..` at `/` stays at `/`, so nothing a client sends reaches above
/// the root. `None` for a path that is not UTF-8.
pub(crate) fn normalize(raw: &[u8]) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    for part in std::str::from_utf8(raw).ok()?.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    Some(parts)
}

/// The absolute form of normalized components, as `realpath` returns it.
pub(crate) fn absolute(parts: &[&str]) -> String {
    format!("/{}", parts.join("/"))
}

/// Where a client path leads.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Place {
    /// `/`, the list of volumes.
    Root,
    /// A path inside the volume called `volume`. The volume's own directory
    /// is the root path. Whether such a volume exists is not decided here.
    Volume { volume: String, path: RepoPath },
}

/// Map a client path. `None` for a path that is not UTF-8, or whose part
/// inside the volume is not a valid repository path.
pub(crate) fn place(raw: &[u8]) -> Option<Place> {
    let parts = normalize(raw)?;
    let Some((volume, rest)) = parts.split_first() else {
        return Some(Place::Root);
    };
    Some(Place::Volume {
        volume: (*volume).to_owned(),
        path: RepoPath::parse(&rest.join("/")).ok()?,
    })
}

/// Whether `name` can name a volume: ASCII letters, digits, `-`, `_` and
/// `.`, 1 to 64 bytes, starting with a letter or digit. A volume name is a
/// directory name in the data directory on every platform.
pub(crate) fn is_volume_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn real(raw: &[u8]) -> Option<String> {
        normalize(raw).map(|parts| absolute(&parts))
    }

    fn inside(volume: &str, path: &str) -> Option<Place> {
        Some(Place::Volume {
            volume: volume.to_owned(),
            path: path.parse().expect("a valid path"),
        })
    }

    #[test]
    fn dots_and_doubled_slashes_collapse() {
        assert_eq!(real(b"/vol/./a//b/").as_deref(), Some("/vol/a/b"));
        assert_eq!(real(b".").as_deref(), Some("/"));
        assert_eq!(real(b"").as_deref(), Some("/"));
        assert_eq!(real(b"//").as_deref(), Some("/"));
    }

    #[test]
    fn a_relative_path_starts_at_the_root() {
        assert_eq!(real(b"vol/a").as_deref(), Some("/vol/a"));
        assert_eq!(place(b"vol/a"), inside("vol", "a"));
    }

    #[test]
    fn dot_dot_resolves_and_never_climbs_above_the_root() {
        assert_eq!(real(b"/vol/a/../b").as_deref(), Some("/vol/b"));
        assert_eq!(real(b"/vol/..").as_deref(), Some("/"));
        assert_eq!(real(b"/../../etc/passwd").as_deref(), Some("/etc/passwd"));
        assert_eq!(real(b"../..").as_deref(), Some("/"));
        assert_eq!(place(b"/vol/../../other/x"), inside("other", "x"));
        assert_eq!(place(b"/vol/a/../.."), Some(Place::Root));
    }

    #[test]
    fn a_name_that_is_not_utf8_is_refused() {
        assert_eq!(normalize(b"/vol/\xff\xfe"), None);
        assert_eq!(place(b"/vol/\xff\xfe"), None);
        assert_eq!(place(b"/\xff/a"), None);
    }

    #[test]
    fn what_the_repository_refuses_is_refused() {
        assert_eq!(place(b"/vol/.git/x"), None);
        assert_eq!(place(b"/vol/a/.JJ"), None);
        assert_eq!(place(b"/vol/a\0b"), None);
        // Lexical only: `realpath` does not look anything up.
        assert_eq!(real(b"/vol/.git/x").as_deref(), Some("/vol/.git/x"));
    }

    #[test]
    fn the_root_a_volume_and_a_path_are_told_apart() {
        assert_eq!(place(b"/"), Some(Place::Root));
        assert_eq!(place(b"/vol"), inside("vol", ""));
        assert_eq!(place(b"/vol/"), inside("vol", ""));
        assert_eq!(place(b"/vol/dir/file.txt"), inside("vol", "dir/file.txt"));
    }

    #[test]
    fn volume_names_are_plain() {
        for good in ["vol", "team-1", "a.b_c", "9lives"] {
            assert!(is_volume_name(good), "{good}");
        }
        for bad in [
            "",
            ".",
            "..",
            ".hidden",
            "a/b",
            "a\\b",
            "a b",
            &"x".repeat(65),
        ] {
            assert!(!is_volume_name(bad), "{bad}");
        }
    }
}
