//! The operation log: reading it, forgetting its old entries, and reclaiming
//! the storage only they referred to.

use crate::volume::{Result, Volume, backend};
use futures::StreamExt as _;
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_walk;
use jj_lib::operation::Operation;
use jj_lib::repo::Repo as _;
use nessie_repo::{OperationId, Pruned, RepoError};
use std::pin::pin;
use std::slice;
use std::time::SystemTime;

impl Volume {
    /// The newest `limit` operations, newest first, without jj's root
    /// operation: that one exists in every repository and records nothing.
    async fn log(&self, limit: usize) -> Result<Vec<Operation>> {
        let root = self.repo.op_store().root_operation_id().clone();
        let mut walk = pin!(op_walk::walk_ancestors(slice::from_ref(
            self.repo.operation()
        )));
        let mut log = Vec::new();
        while log.len() < limit
            && let Some(operation) = walk.next().await
        {
            let operation = operation.map_err(backend)?;
            if *operation.id() != root {
                log.push(operation);
            }
        }
        Ok(log)
    }

    pub(crate) async fn operations(&self, limit: usize) -> Result<Vec<nessie_repo::Operation>> {
        let log = self.log(limit).await?;
        Ok(log
            .iter()
            .map(|operation| nessie_repo::Operation {
                id: OperationId::from_bytes(operation.id().as_bytes()),
                description: operation.metadata().description.clone(),
            })
            .collect())
    }

    pub(crate) async fn prune(&mut self, keep: usize) -> Result<Pruned> {
        let log = self.log(usize::MAX).await?;
        let excess = log.len().saturating_sub(keep);
        if let Some(newest_forgotten) = log.get(keep) {
            self.forget_through(newest_forgotten, excess).await?;
        }
        self.collect_garbage().await?;
        Ok(Pruned { operations: excess })
    }

    /// Forget `newest_forgotten` and everything before it, and record that.
    ///
    /// An operation names its parent, so forgetting the old ones means
    /// rewriting the kept ones onto jj's root operation, which gives them new
    /// ids. The record is written first, on top of the present head, so that
    /// it carries the present state of the volume even when nothing is kept.
    /// It is rewritten with the rest, and the head of the log is swapped to
    /// the rewritten record in one step: the forgetting and its record are
    /// seen together or not at all.
    async fn forget_through(&mut self, newest_forgotten: &Operation, count: usize) -> Result<()> {
        let loader = self.repo.loader().clone();
        let head = self.repo.operation().clone();
        let record = self
            .repo
            .start_transaction()
            .write(format!("prune: forgot {count} operations"))
            .await
            .map_err(backend)?
            .leave_unpublished()
            .operation()
            .clone();
        let rewritten = op_walk::reparent_range(
            loader.op_store().as_ref(),
            slice::from_ref(newest_forgotten),
            slice::from_ref(&record),
            &loader.root_operation().await,
        )
        .await
        .map_err(backend)?;
        let new_head = rewritten.new_head_ids.first().ok_or_else(|| {
            RepoError::Backend("rewriting the operation log left no head".to_owned())
        })?;
        let heads = loader.op_heads_store();
        {
            let _lock = heads.lock().await.map_err(backend)?;
            heads
                .update_op_heads(slice::from_ref(head.id()), new_head)
                .await
                .map_err(backend)?;
        }
        // The index is filed under operation ids, and none of the old ones is
        // left. Dropping it makes the reload index only what the remaining
        // operations reach, which is what lets git let go of the rest.
        if let Some(index) = loader.index_store().downcast_ref::<DefaultIndexStore>() {
            index.reinit().map_err(backend)?;
        }
        self.reload().await
    }

    /// Reclaim what no remaining operation refers to: operations and views
    /// in the operation store, then commits, trees and files in git.
    ///
    /// The cutoff is now, the strictest jj-lib offers. It is safe because
    /// this thread is the volume's only writer and nothing is half-written
    /// between two requests.
    async fn collect_garbage(&self) -> Result<()> {
        let now = SystemTime::now();
        self.repo
            .op_store()
            .gc(slice::from_ref(self.repo.op_id()), now)
            .await
            .map_err(backend)?;
        let heads: Vec<_> = self
            .repo
            .index()
            .all_heads_for_gc()
            .map_err(backend)?
            .collect();
        let store = self.repo.store();
        store.backend().gc(&heads, now).await.map_err(backend)
    }
}
