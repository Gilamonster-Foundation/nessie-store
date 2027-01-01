//! What a server is started with: its settings and the volumes it serves.

use crate::Error;
use nessie_repo::{Repo, WorkspaceId};
use nessie_workspace::Options;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

/// The settings of a [`Server`](crate::Server).
#[derive(Debug, Clone)]
pub struct Config {
    /// The address to listen on. Port 0 picks a free port.
    pub listen: SocketAddr,
    /// Where the host key, the key cache and the spools live.
    pub data_dir: PathBuf,
    /// The logins that may connect at all. Any other login is refused before
    /// its keys are looked up.
    pub allow: Vec<String>,
    /// How long a workspace must go without a write before its change is
    /// finished. Handed to every mount.
    pub quiet: Duration,
    /// How often every mount is ticked. Must not be zero.
    pub tick: Duration,
}

impl Config {
    /// The default time between ticks.
    pub const TICK: Duration = Duration::from_secs(5);

    /// Settings with the default quiet period (two minutes) and tick (five
    /// seconds), and an empty allowlist.
    #[must_use]
    pub fn new(listen: SocketAddr, data_dir: PathBuf) -> Self {
        Self {
            listen,
            data_dir,
            allow: Vec::new(),
            quiet: Options::QUIET,
            tick: Self::TICK,
        }
    }
}

/// What a login may do on a volume. `Read < Write`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// Look, list and read.
    Read,
    /// Everything `Read` may, and every change.
    Write,
}

impl FromStr for Role {
    type Err = Error;

    /// Parses `read`, `write`, `merge` and `admin`. The last two are roles of
    /// the merge loop and the control plane. Here they act as `Write`.
    fn from_str(role: &str) -> Result<Self, Error> {
        match role {
            "read" => Ok(Self::Read),
            "write" | "merge" | "admin" => Ok(Self::Write),
            other => Err(Error::Config(format!("unknown role {other:?}"))),
        }
    }
}

/// One volume a server serves.
#[derive(Clone)]
pub struct Volume {
    /// The volume's name: the directory it appears as under `/`. ASCII
    /// letters, digits, `-`, `_` and `.`, 1 to 64 bytes, starting with a
    /// letter or digit.
    pub name: String,
    /// The volume's history.
    pub repo: Arc<dyn Repo>,
    /// The role of each login. For a login with no entry the volume does not
    /// exist.
    pub access: BTreeMap<String, Role>,
    /// Called with the workspace's id each time a tick finished a change in it,
    /// or a client with its own copy submitted one, so the caller can wake
    /// whatever lands pending changes. It runs on a blocking thread and may
    /// block.
    pub finished: Arc<dyn Fn(&WorkspaceId) + Send + Sync>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_parse_and_order() {
        assert_eq!("read".parse::<Role>().expect("a role"), Role::Read);
        for name in ["write", "merge", "admin"] {
            assert_eq!(name.parse::<Role>().expect("a role"), Role::Write);
        }
        assert!("Write".parse::<Role>().is_err());
        assert!(Role::Read < Role::Write);
    }
}
