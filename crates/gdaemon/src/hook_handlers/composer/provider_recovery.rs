use std::{
    future::Future,
    sync::{Mutex, OnceLock},
    time::Duration,
};

use chrono::{DateTime, Utc};
use gobby_agents::{
    attention::AttentionState,
    host::{
        AttentionHost, NodeComposer, ResponseTargetError, ResponseTerminal, WakeEffect, WakeState,
        WakeTerminal,
    },
    messaging::wake::{LiveWake, LiveWakeDispatcher, WakeRequest, WebChatWake},
    turn::provider_failure::current_provider_failure,
};
use gobby_core::{
    admission::Caller, domain_error::DomainError, postgres_pool::Pool, route_family::BoxFut,
};
use gobby_sessions::hook_rows::HookMutationScope;
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::hook_handlers::stop::RecoveryAttempt;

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
    dispatcher: &LiveWakeDispatcher,
    host: &dyn AttentionHost,
    web_chat: &dyn WebChatWake,
    prompt: &str,
    attempt: RecoveryAttempt,
) -> anyhow::Result<Option<LiveWake>> {
    let host = RecoveryWakeHost {
        inner: host,
        pool,
        binding,
        attempt,
        admitted: OnceLock::new(),
    };
    let request = WakeRequest {
        session: binding.session,
        prompt,
        require_unread: false,
        bypass_debounce: true,
    };
    let wake = dispatcher.dispatch(&host, web_chat, request).await?;
    Ok((host.admitted.get() == Some(&true)).then_some(wake))
}

struct RecoveryWakeHost<'a> {
    inner: &'a dyn AttentionHost,
    pool: &'a Pool,
    binding: WakeBinding<'a>,
    attempt: RecoveryAttempt,
    admitted: OnceLock<bool>,
}

impl RecoveryWakeHost<'_> {
    async fn admits(&self, session: Uuid) -> anyhow::Result<bool> {
        let binding = self.binding;
        if self.attempt.session != session
            || binding.session != session
            || !still_admitted(self.pool, binding).await?
        {
            return Ok(false);
        }
        let failure = current_provider_failure(
            self.pool,
            session,
            binding.scope,
            binding.source,
            binding.external_id,
        )
        .await?;
        Ok(failure.is_some_and(|failure| {
            failure.terminal
                && failure.generation == self.attempt.generation
                && failure.attempts == self.attempt.attempts
        }))
    }
}

impl AttentionHost for RecoveryWakeHost<'_> {
    fn wake_state(&self, session: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        Box::pin(async move {
            // The dispatcher makes this first read after acquiring its per-session lock.
            // Subsequent terminal reads use the normal host revalidation.
            if self.admitted.get().is_none() {
                let admitted = self.admits(session).await.unwrap_or_else(|_| {
                    tracing::warn!(session = %session, "provider recovery admission unavailable");
                    false
                });
                let _ = self.admitted.set(admitted);
            }
            if self.admitted.get() == Some(&true) {
                self.inner.wake_state(session).await
            } else {
                Ok(None)
            }
        })
    }

    fn response_terminal<'a>(
        &'a self,
        entry: &'a AttentionState,
        caller: &'a Caller,
    ) -> BoxFut<'a, Result<Box<dyn ResponseTerminal + 'a>, ResponseTargetError>> {
        self.inner.response_terminal(entry, caller)
    }

    fn lock_terminal<'a>(
        &'a self,
        terminal_id: &'a str,
    ) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        self.inner.lock_terminal(terminal_id)
    }

    fn node_composer<'a>(
        &'a self,
        terminal_id: &'a str,
        machine_id: &'a str,
    ) -> BoxFut<'a, NodeComposer> {
        self.inner.node_composer(terminal_id, machine_id)
    }

    fn wake_sdk<'a>(&'a self, session: Uuid, prompt: &'a str) -> BoxFut<'a, WakeEffect> {
        self.inner.wake_sdk(session, prompt)
    }

    fn record_wake(&self, session: Uuid, sent_at: DateTime<Utc>) -> BoxFut<'_, ()> {
        self.inner.record_wake(session, sent_at)
    }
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
