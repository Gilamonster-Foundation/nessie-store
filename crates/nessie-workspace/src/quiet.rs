//! The quiet period: when the writes stop, flush and finish the change.

use crate::flush::Batch;
use crate::{Error, Mount};
use nessie_repo::{Workspace, describe};
use std::time::Instant;

impl Mount {
    /// Tell the mount what time it is. Call this every few seconds.
    ///
    /// `now` is the only clock a mount has. A write is timed by the first tick
    /// after it, so the quiet period is measured in ticks: when a tick comes
    /// [`Options::quiet`](crate::Options::quiet) or more after the last tick
    /// that saw a write, the mount flushes and then calls
    /// [`Repo::finish`](nessie_repo::Repo::finish).
    ///
    /// It also looks whether the workspace was rebased, and gives the files that
    /// changed a new time.
    ///
    /// Returns the workspace's state when a change was finished, so the caller
    /// can wake whatever lands pending changes. Returns `None` when it is not
    /// time yet, or nothing had changed.
    ///
    /// The description is `"<n> file(s) changed"`, a blank line, then one
    /// path per line that differs from the trunk commit the workspace sits on, at most 40, then `"... and <k> more"`.
    ///
    /// # Errors
    ///
    /// Whatever the flush or the repository failed with. Nothing is lost: the
    /// next attempt comes one quiet period later.
    pub fn tick(&self, now: Instant) -> Result<Option<Workspace>, Error> {
        {
            let _serial = self.serialize();
            let workspace = self.repo.open_workspace(&self.workspace)?;
            self.notice(&mut self.lock(), &workspace, &Batch::default())?;
        }
        {
            let mut st = self.lock();
            if std::mem::take(&mut st.touched) {
                st.last_write = Some(now);
            }
            match st.last_write {
                Some(at) if now.saturating_duration_since(at) >= self.options.quiet => {}
                _ => return Ok(None),
            }
        }
        let finished = self.seal(now);
        if finished.is_err() {
            // Without this every tick would retry against a failing repository.
            self.lock().last_write = Some(now);
        }
        finished
    }

    fn seal(&self, now: Instant) -> Result<Option<Workspace>, Error> {
        // Held to the end, so no other flush adds to what is being described.
        let _serial = self.serialize();
        self.flush_serialized()?;
        {
            let mut st = self.lock();
            // Written while the flush ran: the repository may hold half a
            // save. Sealing waits for a quiet period that starts now.
            if std::mem::take(&mut st.touched) {
                st.last_write = Some(now);
                return Ok(None);
            }
            st.last_write = None;
        }
        // Everything that will land, which is more than this working copy
        // when an earlier change still waits: a finish folds into it. A file
        // that came and went in between is in neither commit.
        let workspace = self.repo.open_workspace(&self.workspace)?;
        let changed = self
            .repo
            .diff(Some(&workspace.base), &workspace.working_copy.commit)?;
        let workspace = self.repo.finish(
            &self.workspace,
            &describe(changed.iter().map(|delta| &delta.path)),
        )?;
        let mut st = self.lock();
        let sealed = workspace.working_copy.change != st.working_change;
        st.working_change = workspace.working_copy.change.clone();
        Ok(sealed.then_some(workspace))
    }
}
