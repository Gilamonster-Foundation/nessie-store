//! Sending the changes that wait.

use crate::state::Made;
use crate::{Copy, Error};
use content_addressable::ContentId;
use content_addressable::store::{NodeStore, NodeStoreExt as _};
use content_addressable::structures::dir_tree::{DirNode, Link};
use nessie_tree::wire::{Code, Id, VERSION, hash};
use nessie_tree::{Change, Nodes, diff, digest};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::thread::sleep;
use std::time::Duration;

/// How often to ask whether a change has landed before leaving it to the next
/// pass. The wait doubles each time, so this is about twelve seconds.
const ASKS: u32 = 8;
const FIRST_WAIT: Duration = Duration::from_millis(50);

impl Copy {
    /// Send every change that waits, oldest first, and wait for each to land.
    /// Returns whether all of them have.
    pub(crate) fn send(&mut self) -> Result<bool, Error> {
        let waiting = self.waiting();
        if waiting.is_empty() {
            return Ok(true);
        }
        // An earlier pass may have sent some and not heard the answer.
        let pending = self.note_landed(&waiting)?;
        if !pending && self.state.waiting().count() > 1 {
            self.fold()?;
        }
        // All that is new in one go. Each command is a connection of its own.
        let mut ids: Vec<Id> = Vec::new();
        let mut from = self.state.base.root;
        for made in &self.state.changes {
            if !made.landed {
                ids.push(made.change.into());
                fresh(&Nodes(&self.store), &from, &made.tree, &mut ids)?;
            }
            from = made.tree;
        }
        // One content may be at many paths.
        ids.sort_by_cached_key(Id::to_bytes);
        ids.dedup();
        let missing = self.state.remote.have(&ids)?;
        if !missing.is_empty() {
            self.state.remote.put(&missing, |id| self.stored(id))?;
        }
        for change in self.waiting() {
            if !self.submit(&change)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn waiting(&self) -> Vec<ContentId> {
        self.state.waiting().map(|made| made.change).collect()
    }

    /// Make one change of those that wait, if the trunk has meanwhile changed a
    /// file that they change too.
    ///
    /// The server keeps both sides of a conflict as files. Sent one by one, a
    /// file that was saved ten times offline would leave ten of them there. Only
    /// the last is what its author wants to keep.
    fn fold(&mut self) -> Result<(), Error> {
        let trunk = self.state.remote.root()?;
        if trunk == self.state.base {
            return Ok(());
        }
        self.fetch_nodes(&trunk.root)?;
        let mut nodes = Nodes(&self.store);
        let changes = &mut self.state.changes;
        let first = changes.iter().take_while(|made| made.landed).count();
        let before = first.checked_sub(1).map(|at| changes[at].clone());
        let from = before
            .as_ref()
            .map_or(self.state.base.root, |made| made.tree);
        let last = changes.last().expect("more than one waits").clone();
        let ours = diff(&nodes, &from, &last.tree)?;
        let theirs = diff(&nodes, &from, &trunk.root)?;
        let clash = theirs.iter().any(|(theirs, _)| {
            ours.iter()
                .any(|(ours, _)| ours.starts_with(theirs) || theirs.starts_with(ours))
        });
        if !clash {
            return Ok(());
        }
        changes.truncate(first);
        // They may have cancelled out.
        if last.tree != from {
            let change = nodes.put_node(&Change {
                nefs: VERSION,
                base: self.state.base.commit.clone(),
                previous: before.map(|made| made.change),
                tree: last.tree,
                made: last.at,
            })?;
            changes.push(Made { change, ..last });
        }
        self.save()
    }

    /// Submit one change and wait until it has landed. `false` if it has not
    /// for some time: it may hold a conflict that waits for a person.
    fn submit(&mut self, change: &ContentId) -> Result<bool, Error> {
        let mut taken = false;
        for ask in 0..ASKS {
            if !taken {
                match self.state.remote.submit(change) {
                    Ok(_) => taken = true,
                    Err(Error::Refused(refusal)) if refusal.code == Code::Busy => {}
                    Err(e) => return Err(e),
                }
            }
            if taken {
                self.note_landed(&[*change])?;
                let landed = |made: &Made| made.change == *change && made.landed;
                if self.state.changes.iter().any(landed) {
                    return Ok(true);
                }
            }
            sleep(FIRST_WAIT * 2_u32.pow(ask));
        }
        Ok(false)
    }

    /// Ask which of `changes` have landed. Returns whether the server holds one
    /// that has not.
    fn note_landed(&mut self, changes: &[ContentId]) -> Result<bool, Error> {
        let status = self.state.remote.status(changes)?;
        for made in &mut self.state.changes {
            made.landed |= status.landed.iter().any(|l| l.change == made.change);
        }
        self.save()?;
        Ok(status.pending)
    }

    /// The size and the bytes of something in the local store.
    fn stored(&self, id: &Id) -> io::Result<(u64, Box<dyn Read + Send>)> {
        use nessie_backend_core::CasBackend as _;
        let digest = digest(hash(id).expect("the copy makes no other ids"));
        let size = self.store.size(&digest).map_err(io::Error::other)?;
        let size = size.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{id} is not in the local store"),
            )
        })?;
        Ok((size, self.store.get(&digest).map_err(io::Error::other)?))
    }
}

/// The nodes and contents that the tree `to` holds and `from` does not. Some
/// may be in `from` elsewhere.
fn fresh<S: NodeStore + ?Sized>(
    store: &S,
    from: &ContentId,
    to: &ContentId,
    ids: &mut Vec<Id>,
) -> Result<(), Error> {
    if from == to {
        return Ok(());
    }
    ids.push((*to).into());
    let (from, to): (Link, Link) = (store.get_node(from)?, store.get_node(to)?);
    let mut todo = vec![(Some(from), to)];
    while let Some((from, to)) = todo.pop() {
        match to {
            Link::File { id, .. } => ids.push(id.into()),
            Link::Symlink { .. } => {}
            Link::Dir { id } => {
                ids.push(id.into());
                let old = match from {
                    Some(Link::Dir { id }) => store.get_node::<DirNode>(&id)?.entries().clone(),
                    _ => BTreeMap::new(),
                };
                for (name, link) in store.get_node::<DirNode>(&id)?.entries() {
                    let was = old.get(name);
                    if was != Some(link) {
                        todo.push((was.cloned(), link.clone()));
                    }
                }
            }
        }
    }
    Ok(())
}
