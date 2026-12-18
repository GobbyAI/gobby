use std::{future::Future, sync::Mutex, time::Duration};

use gobby_agents::{
    host::AttentionHost,
    messaging::wake::{LiveWake, WakeRequest, WebChatWake, dispatch_live_wake},
    turn::provider_failure::current_provider_failure,
};
use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_sessions::hook_rows::HookMutationScope;
use tokio::{sync::OwnedMutexGuard, task::JoinSet};
use uuid::Uuid;

use crate::hook_handlers::stop::RecoveryAttempt;

/// Shares the live wake admission lock with the other session wake callers.
pub trait WakeSerializer: Send + Sync {
    fn lock(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<OwnedMutexGuard<()>>>;
}

#[derive(Clone, Copy)]
pub struct WakeBinding<'a> {
    pub session: Uuid,
    pub scope: HookMutationScope,
    pub source: &'a str,
    pub external_id: &'a str,
}

pub async fn wake_after_binding_check(
    pool: &Pool,
    binding: WakeBinding<'_>,
    gate: &dyn WakeSerializer,
    host: &dyn AttentionHost,
    web_chat: &dyn WebChatWake,
    prompt: &str,
    attempt: RecoveryAttempt,
) -> anyhow::Result<Option<LiveWake>> {
    let _guard = gate.lock(binding.session).await?;
    if attempt.session != binding.session || !still_admitted(pool, binding).await? {
        return Ok(None);
    }
    // The failure can be superseded while recovery is waiting for the shared wake gate.
    let failure = current_provider_failure(
        pool,
        binding.session,
        binding.scope,
        binding.source,
        binding.external_id,
    )
    .await?;
    if !failure.is_some_and(|failure| {
        failure.terminal
            && failure.generation == attempt.generation
            && failure.attempts == attempt.attempts
    }) {
        return Ok(None);
    }
    let request = WakeRequest {
        session: binding.session,
        prompt,
        require_unread: false,
        bypass_debounce: true,
    };
    Ok(Some(dispatch_live_wake(host, web_chat, request).await?))
}

pub(super) async fn still_admitted(pool: &Pool, binding: WakeBinding<'_>) -> anyhow::Result<bool> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT id FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3
             AND source = $4 AND external_id = $5",
            &[
                &binding.session,
                &binding.scope.machine_id,
                &binding.scope.project_id,
                &binding.source,
                &binding.external_id,
            ],
        )
        .await?;
    Ok(row.is_some())
}

/// Owns delayed recovery work and closes admission before cancelling it.
pub struct RecoveryJobs(Mutex<Option<JoinSet<()>>>);

impl RecoveryJobs {
    pub fn new() -> Self {
        Self(Mutex::new(Some(JoinSet::new())))
    }

    pub fn schedule(
        &self,
        delay: Duration,
        job: impl Future<Output = ()> + Send + 'static,
    ) -> anyhow::Result<()> {
        let mut owner = self
            .0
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
        tasks.spawn(async move {
            tokio::time::sleep_until(deadline).await;
            job.await;
        });
        Ok(())
    }

    pub async fn shutdown(&self) {
        let tasks = self
            .0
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
