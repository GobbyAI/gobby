//! Retire inactive chats and stop the live chats owned by a serving generation.

use std::collections::HashSet;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout_at};

use crate::lifecycle::LifecycleEvent;
use crate::ws_config::{ChatMode, ConfigTarget};
use crate::ws_heartbeat::{ChatRuntime, ChatState, LiveConversation};
use crate::ws_turn::TurnIdentity;

const IDLE_AGE: TimeDelta = TimeDelta::minutes(30);
pub(crate) const INTAKE_CLOSED: &str = "Chat is shutting down";

impl ChatRuntime {
    /// Stop intake before taking a shutdown snapshot. The pending-turn insertion uses
    /// the same state mutex, so every admitted preparation is visible to shutdown.
    pub fn close_intake(&self) {
        let state = self.state();
        state.intake_closed.send_if_modified(|closed| {
            let changed = !*closed;
            *closed = true;
            changed
        });
    }

    pub(crate) fn intake_is_closed(&self) -> bool {
        *self.state().intake_closed.borrow()
    }

    /// Expire settings and retire idle providers, preserving the stored conversation.
    pub async fn sweep_idle(&self, now: DateTime<Utc>) {
        let ids: HashSet<_> = {
            let state = self.state();
            state
                .conversations
                .keys()
                .chain(state.pending_configuration.keys())
                .cloned()
                .collect()
        };
        let mut retirements = Vec::new();
        for id in ids {
            let gate = self.configuration_lock(&ConfigTarget::Conversation(id.clone()));
            let Ok(guard) = gate.try_lock_owned() else {
                continue;
            };
            let (target, mut closed) = {
                let mut state = self.state();
                if *state.intake_closed.borrow() {
                    break;
                }
                if state.pending_turns.contains_key(&id) {
                    continue;
                }
                let live = state.conversations.get(&id).map(|(live, _)| live);
                let target = live.map(|live| identity(&id, live));
                if target.as_ref().is_some_and(|target| {
                    state
                        .active_turns
                        .get(&id)
                        .is_some_and(|turn| turn.is_running_for(target))
                }) {
                    continue;
                }
                let stale_live = live.is_some_and(|live| now - live.last_activity >= IDLE_AGE);
                if state.pending_configuration.get(&id).is_some_and(|pending| {
                    pending
                        .updated_at
                        .is_some_and(|updated| now - updated >= IDLE_AGE)
                        && pending.mode.as_deref() != Some(ChatMode::Plan.as_str())
                        && pending.reset_plan_target.is_none()
                }) {
                    state.pending_configuration.remove(&id);
                }
                (
                    target.filter(|_| stale_live),
                    state.intake_closed.subscribe(),
                )
            };
            let (Some(target), Some(host)) = (target, self.turn_host.clone()) else {
                continue;
            };
            let runtime = self.teardown_handle();
            // Own the gate through teardown even if the sweep's caller is cancelled.
            // Shutdown can cut an in-flight idle hook short before it takes the gate.
            retirements.push(tokio::spawn(async move {
                let _guard = guard;
                tokio::select! {
                    biased;
                    _ = closed.changed() => return,
                    () = runtime.notify_retirement(&target, json!({"reason": "idle"})) => {}
                }
                if runtime
                    .end_live_session(host.as_ref(), &id, &target)
                    .await
                    .is_err()
                {
                    tracing::warn!("Idle chat teardown failed");
                }
            }));
        }
        for retirement in retirements {
            if let Err(error) = retirement.await {
                tracing::warn!(%error, "Idle chat teardown task failed");
            }
        }
    }

    /// Bound shutdown by the serving generation's existing stop deadline. A writer
    /// can attempt SessionEnd, while lease loss permits only local cleanup.
    pub async fn shutdown_chats(&self, deadline: Instant, notify_session_end: bool) {
        self.close_intake();
        let ids: HashSet<_> = {
            let state = self.state();
            state
                .conversations
                .keys()
                .chain(state.pending_turns.keys())
                .chain(state.active_turns.keys())
                .cloned()
                .collect()
        };
        let Some(host) = &self.turn_host else {
            return;
        };
        let mut retirements = JoinSet::new();
        for id in ids {
            let runtime = self.teardown_handle();
            let host = host.clone();
            retirements.spawn(async move {
                let now = Instant::now();
                let phase = deadline.saturating_duration_since(now) / 3;
                let hook_deadline = now + phase;
                let gate = runtime.configuration_lock(&ConfigTarget::Conversation(id.clone()));
                let guard = timeout_at(hook_deadline, gate.lock_owned()).await.ok();
                // A busy gate can already be running SessionEnd. Reserve time to
                // stop the provider under its own ownership lock even in that case.
                let Some(target) = runtime.live_target(&id) else {
                    return;
                };
                if guard.is_some() && notify_session_end && runtime.conversation(&id).is_some() {
                    let _ =
                        timeout_at(hook_deadline, runtime.notify_retirement(&target, json!({})))
                            .await;
                }
                let _ = timeout_at(deadline - phase, runtime.shutdown_turn(&target)).await;
                match timeout_at(
                    deadline,
                    runtime.finish_live_session(host.as_ref(), &id, &target),
                )
                .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) => tracing::warn!("Chat shutdown teardown failed"),
                    Err(_) => tracing::warn!("Chat shutdown teardown reached its deadline"),
                }
            });
        }
        while let Some(result) = retirements.join_next().await {
            if let Err(error) = result {
                tracing::warn!(%error, "Chat shutdown task failed");
            }
        }
    }

    async fn notify_retirement(&self, target: &TurnIdentity, data: Value) {
        if claim_session_end(&mut self.state(), target) {
            self.notify_lifecycle(target, LifecycleEvent::SessionEnd, data)
                .await;
        }
    }
}

fn claim_session_end(state: &mut ChatState, target: &TurnIdentity) -> bool {
    if state.retirement_events.get(&target.conversation_id) == Some(target) {
        return false;
    }
    state
        .retirement_events
        .insert(target.conversation_id.clone(), target.clone());
    true
}

fn identity(id: &str, live: &LiveConversation) -> TurnIdentity {
    TurnIdentity {
        conversation_id: id.to_owned(),
        project_id: live.project_id.clone(),
        session_id: live.session_id.clone(),
    }
}
