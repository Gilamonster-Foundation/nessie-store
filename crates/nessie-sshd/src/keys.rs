//! Where a login's public keys come from.

use crate::{Error, login};
use std::io::Read;
use std::time::Duration;

/// Supplies the public keys of a login.
///
/// It is a trait so that tests can stand in for GitHub. The server calls it
/// from a blocking thread, never from the async executor, so an
/// implementation may block.
pub trait KeySource: Send + Sync {
    /// The login's keys as `authorized_keys` text: one key per line. A login
    /// with no keys is an empty string, not an error.
    ///
    /// # Errors
    ///
    /// [`Error::KeySource`] when the source cannot answer. The server then
    /// keeps using the keys it cached earlier.
    fn keys(&self, login: &str) -> Result<String, Error>;
}

/// The keys a GitHub account has published: `GET <base>/<login>.keys`.
#[derive(Debug, Clone)]
pub struct GitHubKeys {
    base: String,
}

/// How long one request may take. A login waits for it.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The most key text accepted. An account's keys are a few kilobytes. The
/// limit keeps a wrong base URL from filling the cache directory.
const MAX_BYTES: u64 = 1 << 20;

impl GitHubKeys {
    /// The keys on `https://github.com`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_base("https://github.com")
    }

    /// The keys on another server with the same `/<login>.keys` route, such
    /// as a GitHub Enterprise host. `base` has no trailing slash.
    #[must_use]
    pub fn with_base(base: impl Into<String>) -> Self {
        Self { base: base.into() }
    }
}

impl Default for GitHubKeys {
    fn default() -> Self {
        Self::new()
    }
}

fn failed(login: &str, why: impl std::fmt::Display) -> Error {
    Error::KeySource(format!("keys of {login}: {why}"))
}

impl KeySource for GitHubKeys {
    fn keys(&self, login: &str) -> Result<String, Error> {
        // The login becomes part of a URL.
        if !login::is_valid(login) {
            return Err(Error::KeySource("not a GitHub login".into()));
        }
        // The blocking client owns a thread and must be made and dropped
        // outside the async executor. Making one per call keeps both on the
        // blocking thread this runs on. A login is fetched about once an hour.
        let client = reqwest::blocking::Client::builder()
            .timeout(TIMEOUT)
            // The answer decides who may log in, so it comes from the host
            // that was asked and no other.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("nessie-sshd/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| failed(login, e))?;
        let response = client
            .get(format!("{}/{login}.keys", self.base))
            .send()
            .map_err(|e| failed(login, e))?;
        if !response.status().is_success() {
            return Err(failed(login, response.status()));
        }
        let mut text = String::new();
        response
            .take(MAX_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|e| failed(login, e))?;
        if text.len() as u64 > MAX_BYTES {
            return Err(failed(login, "the answer is too large"));
        }
        Ok(text)
    }
}
