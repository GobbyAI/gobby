use std::{future::Future, sync::Mutex, time::Duration};

use gobby_agents::{
    host::AttentionHost,
    messaging::wake::{LiveWake, WebChatWake},
};
use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_sessions::hook_rows::HookMutationScope;
use tokio::{sync::OwnedMutexGuard, task::JoinSet};
use uuid::Uuid;

/// Shares the live wake admission lock with the other session wake callers.
pub trait WakeSerializer: Send + Sync {
    fn lock(&self, session: Uuid) -> BoxFut<'_, anyhow::Result<OwnedMutexGuard<()>>>;
}

pub struct WakeBinding<'a> {
    pub session: Uuid,
    pub scope: HookMutationScope,
    pub source: &'a str,
    pub external_id: &'a str,
}

pub async fn wake_after_binding_check(
    _pool: &Pool,
    _binding: WakeBinding<'_>,
    _gate: &dyn WakeSerializer,
    _host: &dyn AttentionHost,
    _web_chat: &dyn WebChatWake,
    _prompt: &str,
) -> anyhow::Result<Option<LiveWake>> {
    Ok(None)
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
