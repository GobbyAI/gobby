//! Entry points for the dormant expansion completion reader and startup sweep.

use std::sync::Arc;

use gobby_agents::completion_wait::{
    CompletionRead, CompletionUnread, CompletionWaiter, DurableCompletion,
};
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_plans::expansion_runs;
use uuid::Uuid;

use crate::expansion_runtime::{STALE_MINUTES, recovery_reason, recovery_settled};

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
    /// Reconcile prepared file and database writes before settling stale runs.
    pub async fn recover_and_run(
        &self,
        compiler: &crate::expansion_compile::ExpansionCompiler,
    ) -> Result<usize, TransactionError> {
        let fence =
            FenceCapture::current_for(&self.pool).unwrap_or_else(|| self.pool.capture_fence());
        fence.with_current_binding(&self.pool, || ())?;
        let recovery = async {
            self.recover_prepared(compiler, fence.clone()).await?;
            self.run().await
        };
        fence.clone().scope(recovery).await
    }

    async fn recover_prepared(
        &self,
        compiler: &crate::expansion_compile::ExpansionCompiler,
        fence: FenceCapture,
    ) -> Result<(), TransactionError> {
        let rows = self
            .pool
            .transaction(None, async |tx| {
                tx.query(
                    "SELECT id FROM expansion_runs WHERE checkpoints_json ? 'compile_prepare'
                     ORDER BY created_at, id",
                    &[],
                )
                .await
            })
            .await?;
        for row in rows {
            let id: Uuid = row.try_get(0)?;
            match compiler.recover_prepared(id, fence.clone()).await {
                Ok(Some(recovered)) if recovery_settled(&recovered) => {
                    if let Some(result) = recovered.run.completion() {
                        fence
                            .with_current_binding(&self.pool, || self.waiter.notify(id, &result))?;
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    fence.with_current_binding(&self.pool, || ())?;
                    tracing::warn!(run_id = %id, reason = recovery_reason(&error),
                        "Expansion preparation is pending");
                }
            }
        }
        Ok(())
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
