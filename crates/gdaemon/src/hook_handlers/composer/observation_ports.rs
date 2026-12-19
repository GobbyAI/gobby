use std::time::{Duration, Instant};

use gobby_agents::turn::{enter_wait, resolve_wait, resumed_work};
use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::handlers::turns::project_turn_evidence;
use gobby_sessions::{
    hook_rows::{HookRows, HookSessionPatch, HookUsage},
    mutate::StatusSink,
};
use gobby_workflows::event::{HookEvent, SessionSource};
use uuid::Uuid;

use super::provider_recovery::{WakeBinding, still_admitted};
use crate::{
    front_door::hook_runtime::git_operation_ownership::{
        GitOperationScope, cancel_hub_git_operation_call,
    },
    hook_handlers::{
        observation::{ObservationPorts, TurnEffect},
        session_start::response::native::SessionStartRuntime,
    },
};

#[cfg(test)]
mod tests;

/// The longest a denial waits on the pool and the session's variable lock.
const GIT_CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

pub trait UsageBroadcast: Sync {
    fn publish<'a>(&'a self, binding: WakeBinding<'a>, model: Option<&'a str>) -> BoxFut<'a, ()>;
}

pub struct NativeObservation<'a> {
    pub pool: &'a Pool,
    pub rows: &'a HookRows<'a>,
    pub status: &'a StatusSink,
    pub binding: Option<WakeBinding<'a>>,
    pub models: &'a dyn SessionStartRuntime,
    pub usage: &'a dyn UsageBroadcast,
}

impl NativeObservation<'_> {
    async fn checked_binding(&self, session: Uuid) -> Option<WakeBinding<'_>> {
        let binding = self.binding.filter(|binding| binding.session == session)?;
        matches!(still_admitted(self.pool, binding).await, Ok(true)).then_some(binding)
    }
}

impl ObservationPorts for NativeObservation<'_> {
    fn observe(&self, name: &str, session: Option<&str>, subtype: Option<&str>) {
        let session = self
            .binding
            .filter(|binding| {
                session.and_then(|id| Uuid::parse_str(id).ok()) == Some(binding.session)
            })
            .map(|binding| binding.session);
        let subtype = match subtype {
            Some(
                "general" | "info" | "warning" | "error" | "approval" | "idle_prompt"
                | "permission_prompt",
            ) => subtype,
            Some(_) => Some("other"),
            None => None,
        };
        tracing::debug!(target: "gobby.hooks", event = name, ?session, ?subtype, "Observed hook event");
    }

    async fn turn(&self, session: Uuid, event: &HookEvent, effect: TurnEffect) {
        if self.checked_binding(session).await.is_none() {
            return;
        }
        let Ok(evidence) = project_turn_evidence(event) else {
            return;
        };
        let token = event.lifecycle.wait_token.as_deref();
        let result = match (effect, token) {
            (TurnEffect::Enter(kind), Some(token)) => {
                enter_wait(
                    self.pool,
                    session,
                    kind,
                    token,
                    evidence,
                    self.status.clone(),
                )
                .await
            }
            (TurnEffect::Resolve(resolution), Some(token)) => {
                resolve_wait(
                    self.pool,
                    session,
                    token,
                    resolution,
                    evidence,
                    self.status.clone(),
                )
                .await
            }
            (TurnEffect::Resume, _) => {
                resumed_work(self.pool, session, evidence, None, self.status.clone()).await
            }
            _ => return,
        };
        if result.is_err() {
            tracing::warn!(%session, "Observed hook turn transition failed");
        }
    }

    async fn cancel_git_operation(&self, session: Uuid, call_id: &str) {
        let Some(binding) = self.checked_binding(session).await else {
            return;
        };
        let scope = GitOperationScope {
            session_id: binding.session,
            machine_id: binding.scope.machine_id,
        };
        let deadline = Instant::now() + GIT_CANCEL_TIMEOUT;
        if cancel_hub_git_operation_call(self.pool, scope, deadline, call_id)
            .await
            .is_err()
        {
            tracing::warn!("Could not cancel the Git operation claim of a denied call");
        }
    }

    async fn resolve_model(&self, source: SessionSource, name: &str) -> Option<String> {
        self.models.resolve_model(source, name).await
    }

    async fn record_model(&self, session: Uuid, model: &str) {
        if self.checked_binding(session).await.is_some()
            && self
                .rows
                .update(
                    session,
                    HookSessionPatch {
                        model: Some(model),
                        ..HookSessionPatch::default()
                    },
                )
                .await
                .is_err()
        {
            tracing::warn!(%session, "Observed hook model update failed");
        }
    }

    async fn update_usage(&self, session: Uuid, usage: HookUsage<'_>) -> bool {
        self.checked_binding(session).await.is_some()
            && matches!(self.rows.update_usage(session, usage).await, Ok(true))
    }

    async fn broadcast_usage(&self, session: Uuid, reported_model: Option<&str>) {
        if let Some(binding) = self.checked_binding(session).await {
            self.usage.publish(binding, reported_model).await;
        }
    }

    fn codex_request_failed(&self, session: Uuid, status: &str, _event: &HookEvent) {
        if self
            .binding
            .is_some_and(|binding| binding.session == session)
            && matches!(status, "failed" | "cancelled")
        {
            tracing::debug!(%session, status, "Observed Codex model request failure");
        }
    }
}
