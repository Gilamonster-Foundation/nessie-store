//! The landing policy, as configuration names it.

use std::fmt;
use std::str::FromStr;
use thiserror::Error;

/// An error from configuring the merge loop.
#[derive(Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum MergeError {
    /// The value is not a landing policy at all.
    #[error("unknown land policy {0:?}: expected trunk, client or review")]
    UnknownLand(String),

    /// The value is a landing policy this version does not implement.
    #[error("land = \"{0}\" is not implemented yet: only \"trunk\" is")]
    LandNotImplemented(Land),
}

/// Where a workspace's finished changes go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Land {
    /// Clean changes land on the trunk as soon as they are finished.
    #[default]
    Trunk,
    /// Changes stay on the client's own branch, kept rebased on the trunk,
    /// until a person or a rule merges them.
    Client,
    /// As `Client`, and the trunk only moves by an explicit merge from someone
    /// allowed to merge.
    Review,
}

impl Land {
    /// Check that this policy can be served.
    ///
    /// # Errors
    ///
    /// [`MergeError::LandNotImplemented`] for every policy but [`Land::Trunk`].
    pub fn ensure_implemented(self) -> Result<(), MergeError> {
        match self {
            Self::Trunk => Ok(()),
            other => Err(MergeError::LandNotImplemented(other)),
        }
    }
}

impl FromStr for Land {
    type Err = MergeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "trunk" => Ok(Self::Trunk),
            "client" => Ok(Self::Client),
            "review" => Ok(Self::Review),
            other => Err(MergeError::UnknownLand(other.to_owned())),
        }
    }
}

impl fmt::Display for Land {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Trunk => "trunk",
            Self::Client => "client",
            Self::Review => "review",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_policy_parses_and_prints_and_only_trunk_is_served() {
        for (text, land) in [
            ("trunk", Land::Trunk),
            ("client", Land::Client),
            ("review", Land::Review),
        ] {
            assert_eq!(text.parse::<Land>(), Ok(land));
            assert_eq!(land.to_string(), text);
        }
        assert_eq!(Land::default(), Land::Trunk);
        assert_eq!(Land::Trunk.ensure_implemented(), Ok(()));
        for land in [Land::Client, Land::Review] {
            let refused = land.ensure_implemented().expect_err("not implemented");
            assert_eq!(refused, MergeError::LandNotImplemented(land));
            assert!(
                refused.to_string().contains(&land.to_string()),
                "the error names the value"
            );
        }
    }

    #[test]
    fn an_unknown_policy_is_an_error_that_names_it() {
        let refused = "Trunk".parse::<Land>().expect_err("case matters");
        assert_eq!(refused, MergeError::UnknownLand("Trunk".to_owned()));
        assert!(refused.to_string().contains("\"Trunk\""));
    }
}
