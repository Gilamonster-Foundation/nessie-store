//! Taking a change that a client made to its own copy of a tree.

use crate::{Error, Nodes, Trees, diff, digest};
use content_addressable::store::NodeStoreExt as _;
use content_addressable::structures::dir_tree::Link;
use content_addressable::{ContentAddressable, ContentError, ContentId, canonical};
use nessie_repo::{CommitId, CommitInfo, Edit, Repo, RepoPath, WorkspaceId, describe};
use serde::{Deserialize, Serialize};
use std::sync::PoisonError;

/// The line of a commit's description that says which change it landed.
const CHANGE: &str = "Nefs-Change: ";
/// The line that says when the client says it made the change.
const MADE: &str = "Nefs-Made: ";

/// One change a client made to its own copy. It is a node like any other: its
/// id comes from what it says, so sending it twice sends one change.
///
/// A client makes its changes one on top of another, from one trunk commit,
/// until the server has all of them. Then it takes the new trunk and starts
/// again from that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    /// The version of the contract it was written for. See
    /// [`wire::VERSION`](crate::wire::VERSION).
    pub nefs: u32,
    /// The trunk commit the client worked from, as text.
    pub base: String,
    /// The change this one was made on top of, made from the same `base`.
    /// Without one, it was made to the tree of `base` itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<ContentId>,
    /// The root of the tree the change made.
    pub tree: ContentId,
    /// When the client says it made the change, in seconds since 1970. A
    /// claim: the server notes it beside its own time.
    pub made: i64,
}

impl ContentAddressable for Change {
    fn canonical_form(&self) -> Result<Vec<u8>, ContentError> {
        canonical::to_canonical_dagcbor(self)
    }
}

/// Why a change was not taken. Nothing was committed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Refused {
    /// The server lacks a part of the change, or the change itself.
    #[error("the server does not have {0}")]
    Missing(String),
    /// The server has published no tree for the commit it was made from.
    #[error("{0} is not a commit to start from")]
    Base(String),
    /// The change before it has not landed, or was made from another commit.
    #[error("the change before it, {0}, has not landed")]
    Previous(ContentId),
    /// It is not a change a volume can take.
    #[error("{0}")]
    Invalid(String),
}

impl Trees {
    /// Take the change `id`, which must be stored already with every node and
    /// content it names, as `workspace`'s pending change. It is recorded under
    /// the workspace's login, whatever it says itself.
    ///
    /// Returns the commit it landed as, if it has landed already. Then nothing
    /// is done: a client that did not hear the answer may send its change again.
    /// `None` means it was taken now, and waits for the merge loop.
    ///
    /// The workspace must be one that only this method writes to.
    ///
    /// # Errors
    ///
    /// [`Error::Refused`] says what is wrong with the change. [`Error::Repo`]
    /// with [`RepoError::Busy`](nessie_repo::RepoError::Busy) means an earlier
    /// change still waits to land, and the client should try again.
    pub fn submit(
        &self,
        repo: &dyn Repo,
        workspace: &WorkspaceId,
        id: &ContentId,
    ) -> Result<Option<CommitId>, Error> {
        // One at a time, so that two copies of one change cannot both find
        // that it has not landed.
        let _one = self
            .submitting
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let change = self.change(id)?;
        let base = CommitId::from_hex(&change.base);
        let published = base.as_ref().map(|base| self.root_of(base)).transpose()?;
        let (Some(base), Some(Some(base_root))) = (base, published) else {
            return Err(Refused::Base(change.base).into());
        };

        // The order matters. With nothing pending here, whatever was taken
        // before has landed, so the log read after this holds it.
        if repo.open_workspace(workspace)?.pending.is_some() {
            return Err(nessie_repo::RepoError::Busy(workspace.clone()).into());
        }
        let log = since(repo, &base)?;
        if let Some(landed) = find(&log, workspace.login(), id) {
            return Ok(Some(landed));
        }
        let seen = match &change.previous {
            None => base_root,
            Some(previous) => {
                let before = self.change(previous)?;
                if before.base != change.base || find(&log, workspace.login(), previous).is_none() {
                    return Err(Refused::Previous(*previous).into());
                }
                before.tree
            }
        };

        let nodes = Nodes(self.blobs());
        let before = self.edits(diff(&nodes, &base_root, &seen)?)?;
        let changes = diff(&nodes, &seen, &change.tree)?;
        let description = format!(
            "{}\n\n{CHANGE}{id}\n{MADE}{}",
            describe(changes.iter().map(|(path, _)| path)),
            time(change.made)?,
        );
        let edits = self.edits(changes)?;
        repo.submit(workspace, &base, before, edits, &description)?;
        Ok(None)
    }

    /// The trunk commit the change `id` from `login` landed as, if it has.
    ///
    /// # Errors
    ///
    /// [`Error::Repo`], [`Error::Node`] or [`Error::Io`] if the history or the
    /// stored trees cannot be read.
    pub fn landed(
        &self,
        repo: &dyn Repo,
        login: &str,
        id: &ContentId,
    ) -> Result<Option<CommitId>, Error> {
        let change = match self.change(id) {
            Ok(change) => change,
            Err(Error::Refused(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(base) = CommitId::from_hex(&change.base) else {
            return Ok(None);
        };
        Ok(find(&since(repo, &base)?, login, id))
    }

    fn change(&self, id: &ContentId) -> Result<Change, Error> {
        let change: Change = match Nodes(self.blobs()).get_node(id) {
            Ok(change) => change,
            Err(content_addressable::store::StoreError::NotFound(_)) => {
                return Err(Refused::Missing(id.to_string()).into());
            }
            Err(content_addressable::store::StoreError::Content(_)) => {
                return Err(Refused::Invalid(format!("{id} is not a change")).into());
            }
            Err(e) => return Err(e.into()),
        };
        if change.nefs != crate::wire::VERSION {
            return Err(Refused::Invalid(format!("{id} is of another version")).into());
        }
        Ok(change)
    }

    /// What a client changed, as edits of the volume. Refused unless every
    /// content is here, and is as long as the tree says.
    fn edits(&self, changes: Vec<(RepoPath, Option<Link>)>) -> Result<Vec<Edit>, Error> {
        let edit = |(path, link)| {
            Ok(match link {
                None => Edit::Remove { path },
                Some(Link::File { id, size, exec, .. }) => {
                    let held = self.blobs().size(&digest(id.digest_bytes()))?;
                    match held {
                        None => return Err(Refused::Missing(id.to_string()).into()),
                        Some(held) if held != size => {
                            let why = format!("{path} is {held} bytes long, not {size}");
                            return Err(Refused::Invalid(why).into());
                        }
                        Some(_) => {}
                    }
                    Edit::Write {
                        path,
                        contents: self.blobs().get(&digest(id.digest_bytes()))?,
                        executable: exec,
                    }
                }
                Some(Link::Symlink { target }) => Edit::Symlink {
                    target: String::from_utf8(target).map_err(|_| {
                        Refused::Invalid(format!("the target of the link {path} is not text"))
                    })?,
                    path,
                },
                Some(Link::Dir { .. }) => unreachable!("a diff names no directories"),
            })
        };
        changes.into_iter().map(edit).collect()
    }
}

/// The trunk's commits after `base`, newest first. All of them, if `base` is
/// not among them.
fn since(repo: &dyn Repo, base: &CommitId) -> Result<Vec<CommitInfo>, Error> {
    let mut limit = 64;
    loop {
        let mut log = repo.trunk_log(limit)?;
        if let Some(at) = log.iter().position(|commit| commit.id == *base) {
            log.truncate(at);
            return Ok(log);
        }
        if log.len() < limit {
            return Ok(log);
        }
        limit *= 4;
    }
}

/// The commit that landed the change `id` from `login`. Only the login's own
/// commits count, so nobody can make another's change look landed.
fn find(log: &[CommitInfo], login: &str, id: &ContentId) -> Option<CommitId> {
    let line = format!("{CHANGE}{id}");
    log.iter()
        .find(|commit| commit.author == login && commit.description.lines().any(|l| l == line))
        .map(|commit| commit.id.clone())
}

fn time(made: i64) -> Result<String, Error> {
    let time = chrono::DateTime::from_timestamp(made, 0)
        .ok_or_else(|| Refused::Invalid("the time of the change is no time".to_owned()))?;
    Ok(time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}
