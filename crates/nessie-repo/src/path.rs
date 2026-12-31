//! Validated names: a path inside a volume, and the identity of a workspace.
//!
//! Both arrive from clients, so both are checked once, here, and every layer
//! below can trust them.

use crate::error::RepoError;
use std::borrow::Borrow;
use std::fmt;
use std::str::FromStr;

/// A path inside a volume, relative to its root.
///
/// Components are separated by `/`. The empty path is the root. A component is
/// never empty, `.` or `..`, and never holds a NUL, so a `RepoPath` cannot
/// escape the volume. `.git` and `.jj` (in any letter case) are refused as
/// components: a tree that holds one cannot be pushed to or checked out by the
/// tools whose metadata directories those are.
///
/// Paths are UTF-8. Ordering is byte order of the whole path.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoPath(String);

impl RepoPath {
    /// The root of the volume.
    #[must_use]
    pub fn root() -> Self {
        Self(String::new())
    }

    /// Parse and validate a path. The empty string is the root.
    ///
    /// # Errors
    ///
    /// [`RepoError::InvalidPath`] for a leading, trailing or doubled `/`, a `.`
    /// or `..` component, a NUL, or a reserved component.
    pub fn parse(path: &str) -> Result<Self, RepoError> {
        if !path.is_empty() {
            path.split('/').try_for_each(check_component)?;
        }
        Ok(Self(path.to_owned()))
    }

    /// The path as a string. The root is the empty string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is the root.
    #[must_use]
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// The path's components, outermost first. The root has none.
    pub fn components(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.0.split('/').filter(|c| !c.is_empty())
    }

    /// The last component. `None` for the root.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.components().next_back()
    }

    /// The containing directory. `None` for the root.
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        if self.is_root() {
            return None;
        }
        let end = self.0.rfind('/').unwrap_or(0);
        Some(Self(self.0[..end].to_owned()))
    }

    /// This path extended by one component.
    ///
    /// # Errors
    ///
    /// [`RepoError::InvalidPath`] if `name` is not a valid single component.
    pub fn join(&self, name: &str) -> Result<Self, RepoError> {
        if name.contains('/') {
            return Err(invalid_path(name, "a component cannot hold '/'"));
        }
        check_component(name)?;
        Ok(if self.is_root() {
            Self(name.to_owned())
        } else {
            Self(format!("{}/{name}", self.0))
        })
    }

    /// Whether this path is `dir` or lies inside it. Every path is inside the root.
    #[must_use]
    pub fn starts_with(&self, dir: &Self) -> bool {
        dir.is_root()
            || self.0 == dir.0
            || (self.0.starts_with(&dir.0) && self.0.as_bytes().get(dir.0.len()) == Some(&b'/'))
    }
}

fn check_component(component: &str) -> Result<(), RepoError> {
    let reason = if component.is_empty() {
        "empty component"
    } else if component == "." || component == ".." {
        "'.' and '..' are not allowed"
    } else if component.contains('\0') {
        "NUL is not allowed"
    } else if component.eq_ignore_ascii_case(".git") || component.eq_ignore_ascii_case(".jj") {
        "'.git' and '.jj' are reserved"
    } else {
        return Ok(());
    };
    Err(invalid_path(component, reason))
}

fn invalid_path(what: &str, reason: &str) -> RepoError {
    RepoError::InvalidPath(format!("{what:?}: {reason}"))
}

impl FromStr for RepoPath {
    type Err = RepoError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for RepoPath {
    /// The root prints as `/`, any other path as its components joined by `/`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.is_root() { "/" } else { &self.0 })
    }
}

impl fmt::Debug for RepoPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RepoPath({:?})", self.0)
    }
}

/// Lets an ordered map keyed by `RepoPath` be searched by `&str`. The derived
/// `Eq`, `Ord` and `Hash` are those of the inner string, as `Borrow` requires.
impl Borrow<str> for RepoPath {
    fn borrow(&self) -> &str {
        &self.0
    }
}

/// Who a workspace belongs to and what it is called: `<login>/<name>`.
///
/// The login authors every commit the workspace makes. Both parts are limited
/// to ASCII letters, digits, `-`, `_` and `.`, 1 to 64 bytes, starting with a
/// letter or digit. `..`, a trailing `.` and a trailing `.lock` are refused, so
/// the pair is always usable inside a git reference name.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceId {
    login: String,
    name: String,
}

impl WorkspaceId {
    /// Validate a login and a workspace name.
    ///
    /// # Errors
    ///
    /// [`RepoError::InvalidName`] if either part breaks the rules above.
    pub fn new(login: &str, name: &str) -> Result<Self, RepoError> {
        check_name(login)?;
        check_name(name)?;
        Ok(Self {
            login: login.to_owned(),
            name: name.to_owned(),
        })
    }

    /// The owner's login. It is the author of the workspace's commits.
    #[must_use]
    pub fn login(&self) -> &str {
        &self.login
    }

    /// The workspace's name, unique within its login.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

fn check_name(name: &str) -> Result<(), RepoError> {
    let reason = if name.is_empty() || name.len() > 64 {
        "must be 1 to 64 bytes"
    } else if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        "only ASCII letters, digits, '-', '_' and '.' are allowed"
    } else if !name.as_bytes()[0].is_ascii_alphanumeric() {
        "must start with a letter or digit"
    } else if name.contains("..") || name.ends_with('.') || name.ends_with(".lock") {
        "'..', a trailing '.' and a trailing '.lock' are not allowed"
    } else {
        return Ok(());
    };
    Err(RepoError::InvalidName(format!("{name:?}: {reason}")))
}

impl fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.login, self.name)
    }
}

impl fmt::Debug for WorkspaceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WorkspaceId({self})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(s: &str) -> RepoPath {
        RepoPath::parse(s).expect("valid path")
    }

    #[test]
    fn valid_paths_parse_and_print() {
        assert!(path("").is_root());
        assert_eq!(path("").to_string(), "/");
        assert_eq!(path("a/b.txt").to_string(), "a/b.txt");
        assert_eq!(
            path("a/b/c").components().collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(path("notes/.gitignore").name(), Some(".gitignore"));
        assert_eq!(
            "a b/ü"
                .parse::<RepoPath>()
                .expect("spaces and UTF-8")
                .as_str(),
            "a b/ü"
        );
    }

    #[test]
    fn paths_that_could_escape_or_break_a_tree_are_refused() {
        for bad in [
            "/a",
            "a/",
            "a//b",
            ".",
            "..",
            "a/../b",
            "a/./b",
            "a\0b",
            ".git",
            "a/.GIT/config",
            ".jj/repo",
        ] {
            assert!(
                matches!(RepoPath::parse(bad), Err(RepoError::InvalidPath(_))),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn parent_name_and_join_agree() {
        let p = path("a/b/c");
        assert_eq!(p.parent(), Some(path("a/b")));
        assert_eq!(path("a").parent(), Some(RepoPath::root()));
        assert_eq!(RepoPath::root().parent(), None);
        assert_eq!(RepoPath::root().name(), None);
        assert_eq!(path("a/b").join("c").expect("join"), p);
        assert_eq!(RepoPath::root().join("a").expect("join"), path("a"));
        for bad in ["", "..", "x/y", ".git"] {
            assert!(
                path("a").join(bad).is_err(),
                "join({bad:?}) must be refused"
            );
        }
    }

    #[test]
    fn starts_with_respects_component_boundaries() {
        assert!(path("a/b").starts_with(&path("a")));
        assert!(path("a").starts_with(&path("a")));
        assert!(path("a/b").starts_with(&RepoPath::root()));
        assert!(!path("ab").starts_with(&path("a")));
        assert!(!path("a").starts_with(&path("a/b")));
    }

    #[test]
    fn workspace_ids_validate_both_parts() {
        let id = WorkspaceId::new("octo-cat", "mbp_1.home").expect("valid");
        assert_eq!((id.login(), id.name()), ("octo-cat", "mbp_1.home"));
        assert_eq!(id.to_string(), "octo-cat/mbp_1.home");
        let long = "a".repeat(65);
        for bad in [
            "",
            "a/b",
            "-a",
            ".a",
            "a..b",
            "a.",
            "a.lock",
            "a b",
            "é",
            long.as_str(),
        ] {
            assert!(
                matches!(WorkspaceId::new(bad, "ok"), Err(RepoError::InvalidName(_))),
                "login {bad:?} must be refused"
            );
            assert!(
                matches!(WorkspaceId::new("ok", bad), Err(RepoError::InvalidName(_))),
                "name {bad:?} must be refused"
            );
        }
    }
}
