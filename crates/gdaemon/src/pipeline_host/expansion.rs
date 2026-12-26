//! Entry points for the dormant expansion completion reader and startup sweep.
//!
//! This reader treats `compiled` as pending. Python can notify a compile-only
//! waiter after a run reaches `compiled` with auto-apply disabled. Before
//! activating this reader, task #27395 must define the compile-only outcome and
//! verify it both for a live waiter and for a waiter resumed after restart.

use std::sync::Arc;

use gobby_agents::completion_wait::{
    CompletionRead, CompletionUnread, CompletionWaiter, DurableCompletion,
};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_plans::expansion_runs;
use uuid::Uuid;

const STALE_MINUTES: i32 = 30;

pub(super) struct ExpansionReads(pub(super) Arc<Pool>);

impl CompletionRead for ExpansionReads {
    fn read(&self, completion_id: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>> {
        Box::pin(async move {
            let run = self
                .0
                .transaction(None, async |tx| {
                    expansion_runs::get(tx, completion_id).await
                })
                .await
                .map_err(|_| CompletionUnread)?;
            Ok(match run {
                Some(run) => match run.completion() {
                    Some(result) => DurableCompletion::Settled(result),
                    None => DurableCompletion::Pending,
                },
                None => DurableCompletion::Missing,
            })
        })
    }
}

/// Native startup entry point for stale expansion runs.
pub struct ExpansionCleanup {
    pool: Arc<Pool>,
    waiter: Arc<CompletionWaiter>,
}

impl ExpansionCleanup {
    /// Startup entry while prepared recovery is still unavailable.
    pub async fn recover_and_run(
        &self,
        _compiler: &crate::expansion_compile::ExpansionCompiler,
    ) -> Result<usize, TransactionError> {
        self.run().await
    }

    /// Build the dormant cleanup with the startup lease pool and pipeline waiter.
    pub fn new(pool: Arc<Pool>, waiter: Arc<CompletionWaiter>) -> Self {
        Self { pool, waiter }
    }

    /// Run the startup sweep, returning the number of runs committed as failed.
    pub async fn run(&self) -> Result<usize, TransactionError> {
        let failed = expansion_runs::cleanup_stale_runs(&self.pool, STALE_MINUTES, None).await?;
        let count = failed.len();
        if count > 0 {
            tracing::warn!("Failed {count} stale expansion runs");
        }
        for run in &failed {
            // The write fence covers the commit. A refusal or failed commit cannot reach here.
            if let Some(result) = run.completion() {
                self.waiter.notify(run.id, &result);
            }
        }
        Ok(count)
    }
}
