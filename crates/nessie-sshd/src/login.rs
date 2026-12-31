//! Who may log in: the allowlist, and each login's keys with their cache.

use crate::KeySource;
use russh::keys::{HashAlg, PublicKey};
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};
use tracing::{error, warn};

/// A cached key set older than this is fetched again before it is used.
const MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// A key that is not in the cached set triggers a fetch only when the cache
/// is at least this old. Anyone can offer any key for a login they know, so
/// without the floor a stranger could make the server query the key source
/// as fast as they can connect.
const MISMATCH_FLOOR: Duration = Duration::from_secs(10);

/// Whether `login` is a name GitHub could have issued: ASCII letters, digits
/// and `-`, 1 to 39 bytes. A login is used as a file name and in a URL, so
/// nothing else gets that far.
pub(crate) fn is_valid(login: &str) -> bool {
    (1..=39).contains(&login.len())
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Why a login attempt was refused. The text goes to the log, never to the
/// client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    InvalidLogin,
    NotAllowed,
    NoKeys,
    UnknownKey,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidLogin => "the login is not a valid name",
            Self::NotAllowed => "the login is not on the allowlist",
            Self::NoKeys => "the key source failed and no keys are cached for the login",
            Self::UnknownKey => "the key is not one of the login's keys",
        })
    }
}

/// The SHA-256 fingerprint of a key, as OpenSSH prints it.
pub(crate) fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

/// The keys in `authorized_keys` text. A line that is not a key this build
/// can read is skipped: it can never match an offered key.
fn parse(text: &str) -> Vec<PublicKey> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| PublicKey::from_openssh(line).ok())
        .collect()
}

/// Keys are compared by their key data, so a comment makes no difference.
fn lists(text: &str, offered: &PublicKey) -> bool {
    parse(text)
        .iter()
        .any(|key| key.key_data() == offered.key_data())
}

fn fingerprints(text: &str) -> BTreeSet<String> {
    parse(text).iter().map(fingerprint).collect()
}

/// The allowlist and the key cache.
pub(crate) struct Logins {
    allow: BTreeSet<String>,
    /// `<data_dir>/keys`. One file per login, holding `authorized_keys` text.
    cache: PathBuf,
    source: Arc<dyn KeySource>,
    /// Numbers the scratch files, so two fetches for one login at once do
    /// not write the same one.
    scratch: AtomicU64,
}

impl Logins {
    pub(crate) fn new(allow: &[String], cache: PathBuf, source: Arc<dyn KeySource>) -> Self {
        Self {
            allow: allow.iter().cloned().collect(),
            cache,
            source,
            scratch: AtomicU64::new(0),
        }
    }

    /// Decide whether `offered` may log in as `login`. This reads files and
    /// may call the key source, so it runs on a blocking thread.
    pub(crate) fn check(&self, login: &str, offered: &PublicKey) -> Result<(), Refusal> {
        if !is_valid(login) {
            return Err(Refusal::InvalidLogin);
        }
        // Before any fetch: a login that is not allowed costs the key source
        // nothing and learns nothing.
        if !self.allow.contains(login) {
            return Err(Refusal::NotAllowed);
        }
        let (mut text, age) = match self.cached(login) {
            Some((text, age)) => (Some(text), age),
            None => (None, Duration::MAX),
        };
        let stale = age > MAX_AGE;
        if stale {
            // A failed fetch leaves the cached set in use, however old it is:
            // a key source that is down must not lock everyone out. Each
            // login then waits for one failed fetch.
            if let Some(fresh) = self.fetch(login, text.as_deref()) {
                text = Some(fresh);
            }
        }
        let Some(text) = text else {
            return Err(Refusal::NoKeys);
        };
        if lists(&text, offered) {
            return Ok(());
        }
        // The key may have been added since the cache was written.
        if !stale
            && age >= MISMATCH_FLOOR
            && let Some(fresh) = self.fetch(login, Some(&text))
            && lists(&fresh, offered)
        {
            return Ok(());
        }
        Err(Refusal::UnknownKey)
    }

    /// The cached key text of `login` and how old it is. A time in the
    /// future counts as too old to trust.
    fn cached(&self, login: &str) -> Option<(String, Duration)> {
        let path = self.cache.join(login);
        let text = fs::read_to_string(&path).ok()?;
        let age = fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| SystemTime::now().duration_since(at).ok())
            .unwrap_or(Duration::MAX);
        Some((text, age))
    }

    /// Ask the key source, and replace the cache with the answer. `None`
    /// when the source failed.
    fn fetch(&self, login: &str, old: Option<&str>) -> Option<String> {
        let fresh = match self.source.keys(login) {
            Ok(fresh) => fresh,
            Err(e) => {
                warn!(login, error = %e, "could not refresh the login's keys");
                return None;
            }
        };
        if let Some(old) = old {
            let (before, after) = (fingerprints(old), fingerprints(&fresh));
            if before != after {
                warn!(login, ?before, ?after, "the login's key set changed");
            }
        }
        // Written whole and moved into place, so a reader never sees half a
        // key set. The answer is used even if it cannot be kept.
        let path = self.cache.join(login);
        let n = self.scratch.fetch_add(1, Ordering::Relaxed);
        let scratch = self.cache.join(format!("{login}.{n}.tmp"));
        if let Err(e) = fs::write(&scratch, &fresh).and_then(|()| fs::rename(&scratch, &path)) {
            error!(login, error = %e, "could not cache the login's keys");
        }
        Some(fresh)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;
    use russh::keys::{Algorithm, PrivateKey};
    use std::fs::File;
    use std::sync::Mutex;

    /// A key source that answers from a string and counts its calls.
    #[derive(Default)]
    struct Fixed {
        text: Mutex<Option<String>>,
        calls: Mutex<usize>,
    }

    impl Fixed {
        fn set(&self, text: Option<String>) {
            *self.text.lock().expect("lock") = text;
        }

        fn calls(&self) -> usize {
            *self.calls.lock().expect("lock")
        }
    }

    impl KeySource for Fixed {
        fn keys(&self, _login: &str) -> Result<String, Error> {
            *self.calls.lock().expect("lock") += 1;
            let text = self.text.lock().expect("lock").clone();
            text.ok_or_else(|| Error::KeySource("down".into()))
        }
    }

    fn key() -> PublicKey {
        PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .expect("a key")
            .public_key()
            .clone()
    }

    fn line(key: &PublicKey) -> String {
        key.to_openssh().expect("a key line")
    }

    fn logins(dir: &tempfile::TempDir, source: &Arc<Fixed>) -> Logins {
        Logins::new(&["alice".to_owned()], dir.path().to_owned(), source.clone())
    }

    fn age(dir: &tempfile::TempDir, by: Duration) {
        File::options()
            .write(true)
            .open(dir.path().join("alice"))
            .expect("the cache file")
            .set_modified(SystemTime::now() - by)
            .expect("set the time");
    }

    #[test]
    fn login_names_follow_githubs_rule() {
        for good in ["a", "alice", "A-1", &"x".repeat(39)] {
            assert!(is_valid(good), "{good}");
        }
        for bad in ["", "a b", "a/b", "..", "a.b", "a_b", "é", &"x".repeat(40)] {
            assert!(!is_valid(bad), "{bad}");
        }
    }

    #[test]
    fn a_login_off_the_allowlist_never_reaches_the_source() {
        let (dir, source) = (
            tempfile::tempdir().expect("dir"),
            Arc::new(Fixed::default()),
        );
        let offered = key();
        source.set(Some(line(&offered)));
        let logins = logins(&dir, &source);
        assert_eq!(logins.check("bob", &offered), Err(Refusal::NotAllowed));
        assert_eq!(
            logins.check("../alice", &offered),
            Err(Refusal::InvalidLogin)
        );
        assert_eq!(source.calls(), 0);
    }

    #[test]
    fn keys_match_by_key_data_and_are_cached() {
        let (dir, source) = (
            tempfile::tempdir().expect("dir"),
            Arc::new(Fixed::default()),
        );
        let offered = key();
        source.set(Some(format!(
            "# a comment\n\nnot a key\n{} someone@example\n",
            line(&offered)
        )));
        let logins = logins(&dir, &source);
        assert_eq!(logins.check("alice", &offered), Ok(()));
        assert_eq!(logins.check("alice", &offered), Ok(()));
        assert_eq!(source.calls(), 1, "the second check used the cache");
    }

    #[test]
    fn an_old_cache_is_refreshed_and_survives_a_failing_source() {
        let (dir, source) = (
            tempfile::tempdir().expect("dir"),
            Arc::new(Fixed::default()),
        );
        let offered = key();
        source.set(Some(line(&offered)));
        let logins = logins(&dir, &source);
        assert_eq!(logins.check("alice", &offered), Ok(()));

        age(&dir, MAX_AGE + Duration::from_secs(60));
        assert_eq!(logins.check("alice", &offered), Ok(()));
        assert_eq!(source.calls(), 2, "an old cache is fetched again");

        age(&dir, MAX_AGE * 48);
        source.set(None);
        assert_eq!(logins.check("alice", &offered), Ok(()));
        assert_eq!(source.calls(), 3);
        assert_eq!(
            logins.check("alice", &key()),
            Err(Refusal::UnknownKey),
            "a failing source makes no other key valid"
        );
    }

    #[test]
    fn no_cache_and_a_failing_source_refuses() {
        let (dir, source) = (
            tempfile::tempdir().expect("dir"),
            Arc::new(Fixed::default()),
        );
        assert_eq!(
            logins(&dir, &source).check("alice", &key()),
            Err(Refusal::NoKeys)
        );
    }

    #[test]
    fn an_unknown_key_refreshes_once_the_cache_is_past_the_floor() {
        let (dir, source) = (
            tempfile::tempdir().expect("dir"),
            Arc::new(Fixed::default()),
        );
        let (first, second) = (key(), key());
        source.set(Some(line(&first)));
        let logins = logins(&dir, &source);
        assert_eq!(logins.check("alice", &first), Ok(()));

        source.set(Some(format!("{}\n{}\n", line(&first), line(&second))));
        assert_eq!(logins.check("alice", &second), Err(Refusal::UnknownKey));
        assert_eq!(source.calls(), 1, "a cache this fresh is not fetched again");

        age(&dir, MISMATCH_FLOOR + Duration::from_secs(50));
        assert_eq!(logins.check("alice", &second), Ok(()));
        assert_eq!(source.calls(), 2);
    }
}
