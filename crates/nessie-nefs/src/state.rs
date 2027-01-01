//! What a copy remembers between passes, in `.nefs-local`.

use crate::{Error, Remote};
use content_addressable::ContentId;
use nessie_tree::wire::Root;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write as _};
use std::path::Path;

/// The directory at the top of a copy that holds all of this.
pub(crate) const LOCAL: &str = ".nefs-local";

/// Whether a path of a volume would lie in there. Such a file stays out: the
/// volume does not decide what a copy remembers.
pub(crate) fn is_local(path: &str) -> bool {
    let first = path.split('/').next();
    first.is_some_and(|name| name.eq_ignore_ascii_case(LOCAL))
}

/// Where a copy stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct State {
    pub(crate) remote: Remote,
    /// The trunk commit that changes are made from.
    pub(crate) base: Root,
    /// The changes made from `base`, oldest first, each on top of the last.
    pub(crate) changes: Vec<Made>,
    /// The tree that the folder held when it was last looked at. What differs
    /// from it is the user's doing.
    pub(crate) disk: ContentId,
    /// A trunk the folder was being brought up to. Every content is here
    /// already, so this can be finished without a network.
    pub(crate) fetching: Option<Root>,
    /// Paths where something of the user's was in the way of the trunk.
    pub(crate) in_the_way: BTreeSet<String>,
    /// When a pass last reached its end, in seconds since 1970.
    pub(crate) synced: Option<i64>,
    /// Why the last pass did not.
    pub(crate) trouble: Option<String>,
    /// How many bytes may be kept here. Only for a mounted copy, where contents
    /// come when they are read and may go again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) budget: Option<u64>,
}

/// A change that was captured here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Made {
    pub(crate) change: ContentId,
    /// The tree it made.
    pub(crate) tree: ContentId,
    /// When, in seconds since 1970.
    pub(crate) at: i64,
    /// Whether it is on the trunk. Until then its contents are kept here.
    pub(crate) landed: bool,
}

impl State {
    /// The tree the next change is made to.
    pub(crate) fn tree(&self) -> ContentId {
        self.changes.last().map_or(self.base.root, |made| made.tree)
    }

    pub(crate) fn waiting(&self) -> impl Iterator<Item = &Made> {
        self.changes.iter().filter(|made| !made.landed)
    }
}

/// Write `value` whole or not at all, and make sure of it.
pub(crate) fn save(path: &Path, value: &impl Serialize) -> Result<(), Error> {
    let scratch = path.with_extension("new");
    let mut to = BufWriter::new(File::create(&scratch)?);
    serde_json::to_writer(&mut to, value).map_err(std::io::Error::from)?;
    to.flush()?;
    to.get_ref().sync_all()?;
    Ok(fs::rename(scratch, path)?)
}

pub(crate) fn load<T: DeserializeOwned>(path: &Path) -> Result<T, Error> {
    let from = BufReader::new(File::open(path)?);
    serde_json::from_reader(from)
        .map_err(|e| Error::Invalid(format!("{} is damaged: {e}", path.display())))
}
