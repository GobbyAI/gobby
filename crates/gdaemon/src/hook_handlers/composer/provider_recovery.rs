use std::{
    future::Future,
    sync::Mutex,
    time::{Duration, Instant},
};

use gobby_agents::turn::provider_failure::current_provider_failure;
use gobby_core::postgres_pool::{FenceCapture, Pool, PoolError};
use gobby_sessions::hook_rows::HookMutationScope;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::hook_handlers::{shell_receipts::check_settlement_cutoff, stop::RecoveryAttempt};

#[derive(Clone, Copy)]
pub struct WakeBinding<'a> {
    pub session: Uuid,
    pub scope: HookMutationScope,
    pub source: &'a str,
    pub external_id: &'a str,
}

/// Whether `binding` is still admitted and `attempt` still names its current terminal provider
/// failure. A resume is queued only after this passes.
pub(super) async fn recovery_admitted(
    pool: &Pool,
    binding: WakeBinding<'_>,
    attempt: RecoveryAttempt,
) -> anyhow::Result<bool> {
    if attempt.session != binding.session || !still_admitted(pool, binding).await? {
        return Ok(false);
    }
    let failure = current_provider_failure(
        pool,
        binding.session,
        binding.scope,
        binding.source,
        binding.external_id,
    )
    .await?;
    Ok(failure.is_some_and(|failure| {
        failure.terminal
            && failure.generation == attempt.generation
            && failure.attempts == attempt.attempts
    }))
}

pub(super) async fn still_admitted(pool: &Pool, binding: WakeBinding<'_>) -> anyhow::Result<bool> {
    still_admitted_until(pool, binding, None, &mut AdmissionCheckout::default()).await
}

#[derive(Default)]
pub(super) struct AdmissionCheckout {
    pub(super) attempted: bool,
    pub(super) acquired_at: Option<Instant>,
}

pub(super) async fn still_admitted_until(
    pool: &Pool,
    binding: WakeBinding<'_>,
    cutoff: Option<Instant>,
    checkout: &mut AdmissionCheckout,
) -> anyhow::Result<bool> {
    let sql = "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3
             AND source = $4 AND external_id = $5";
    let params: [&(dyn tokio_postgres::types::ToSql + Sync); 5] = [
        &binding.session,
        &binding.scope.machine_id,
        &binding.scope.project_id,
        &binding.source,
        &binding.external_id,
    ];
    check_settlement_cutoff(cutoff)?;
    let row = match cutoff {
        Some(cutoff) => {
            check_settlement_cutoff(FenceCapture::cutoff().map(|at| at.into_std()))?;
            checkout.attempted = true;
            pool.transaction_until(cutoff.into(), None, async |txn| {
                checkout.acquired_at = Some(Instant::now());
                Ok::<_, anyhow::Error>(txn.query_opt(sql, &params).await?)
            })
            .await?
        }
        None => {
            let connection = pool.get_with_cutoff_reason().await;
            checkout.attempted = !matches!(
                &connection,
                Err(PoolError::CheckoutCutoff { attempted: false })
            );
            let client = connection?;
            checkout.acquired_at = Some(Instant::now());
            client.query_opt(sql, &params).await?
        }
    };
    Ok(row.is_some())
}

/// Owns delayed recovery work and closes admission before cancelling it.
pub struct RecoveryJobs {
    jobs: Mutex<Option<JoinSet<()>>>,
    #[cfg(test)]
    scheduled: std::sync::atomic::AtomicUsize,
}

impl RecoveryJobs {
    pub fn new() -> Self {
        Self {
            jobs: Mutex::new(Some(JoinSet::new())),
            #[cfg(test)]
            scheduled: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub(crate) fn scheduled_jobs(&self) -> usize {
        self.scheduled.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn schedule(
        &self,
        delay: Duration,
        job: impl Future<Output = ()> + Send + 'static,
    ) -> anyhow::Result<()> {
        let mut owner = self
            .jobs
            .lock()
            .map_err(|_| anyhow::anyhow!("provider recovery owner failed"))?;
        let tasks = owner
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("provider recovery owner is shutting down"))?;
        while let Some(result) = tasks.try_join_next() {
            if result.is_err() {
                tracing::warn!(target: "gobby.hooks", "provider recovery task failed");
            }
        }
        let deadline = tokio::time::Instant::now() + delay;
        tasks.spawn(FenceCapture::carry_apart(async move {
            tokio::time::sleep_until(deadline).await;
            job.await;
        }));
        #[cfg(test)]
        self.scheduled
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn join_test_jobs(&self) -> anyhow::Result<()> {
        let tasks = self
            .jobs
            .lock()
            .map_err(|_| anyhow::anyhow!("test job owner was poisoned"))?
            .take();
        if let Some(mut tasks) = tasks {
            while let Some(result) = tasks.join_next().await {
                result?;
            }
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        let tasks = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut tasks) = tasks {
            tasks.shutdown().await;
        }
    }
}

impl Default for RecoveryJobs {
    fn default() -> Self {
        Self::new()
    }
}
