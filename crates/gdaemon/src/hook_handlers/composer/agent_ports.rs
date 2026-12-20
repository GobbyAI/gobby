use gobby_agents::turn::{
    KeylessBeginReplay, TurnEvidence, TurnTransition, begin_replayed_turn, begin_turn,
    end_turn::end_turn,
};
use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::{
    hook_rows::{HookRows, HookSessionPatch},
    inherited_tty_subagent::count_inherited_tty_subagent,
    model::SessionRow,
    mutate::StatusSink,
};
use gobby_workflows::event::{HookEvent, TurnDisposition};
use serde_json::Value;
use uuid::Uuid;

use super::provider_recovery::{WakeBinding, still_admitted};
use super::stop_ports::NativeStop;
use crate::hook_handlers::{
    agent::{
        AgentHostEffects, AgentSessionAction, AgentSessionEffects, AgentTurns, SubagentAdjustment,
    },
    session_start::{
        admission::native::start_row,
        response::{context_variables::update_variables, native::SessionStartRuntime},
    },
    stop::StopPorts,
};

pub trait AgentHostServices: Send + Sync {
    fn report_attention<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
    fn dispatch_summary<'a>(
        &'a self,
        binding: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

pub struct NativeAgentHost<'a> {
    pub agent: &'a NativeAgent<'a>,
    pub stop: &'a NativeStop,
    pub services: &'a dyn AgentHostServices,
}

impl AgentHostEffects for NativeAgentHost<'_> {
    fn report_attention<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            if let Some(session) = self.stop.admitted_session()
                && let Some(binding) = self.agent.checked_binding(session).await?
            {
                self.services.report_attention(binding, event).await?;
            }
            Ok(())
        })
    }

    fn mirror_completed_turn<'a>(
        &'a self,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            if let Some(session) = self.stop.admitted_session() {
                let targets = self.stop.mirror_targets(session);
                if targets.telegram || targets.voice {
                    let expected = event
                        .data
                        .get("last_assistant_message")
                        .and_then(Value::as_str);
                    self.stop
                        .complete_turn(session, expected)
                        .await
                        .map_err(|_| unavailable())?;
                }
            }
            Ok(())
        })
    }

    fn dispatch_summary<'a>(
        &'a self,
        session: &'a SessionRow,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            if let Some(binding) = self.agent.checked_binding(session.id).await? {
                self.services.dispatch_summary(binding).await?;
            }
            Ok(())
        })
    }
}

pub trait AgentPromptEffects: Send + Sync {
    fn composer_submitted<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
    fn bind_task_turn<'a>(
        &'a self,
        binding: WakeBinding<'a>,
        event: &'a HookEvent,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
    fn clear_background_waits<'a>(
        &'a self,
        binding: WakeBinding<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>>;
}

pub struct NativeAgent<'a> {
    pub pool: &'a Pool,
    pub rows: &'a HookRows<'a>,
    pub status: &'a StatusSink,
    pub models: &'a (dyn SessionStartRuntime + Send),
    pub prompts: &'a dyn AgentPromptEffects,
    pub binding: Option<WakeBinding<'a>>,
}

impl NativeAgent<'_> {
    async fn checked_binding(
        &self,
        session: Uuid,
    ) -> Result<Option<WakeBinding<'_>>, HandlerError> {
        let Some(binding) = self.binding.filter(|binding| binding.session == session) else {
            return Ok(None);
        };
        Ok(still_admitted(self.pool, binding)
            .await
            .map_err(|_| unavailable())?
            .then_some(binding))
    }
}

impl AgentSessionEffects for NativeAgent<'_> {
    fn apply<'a>(
        &'a self,
        session: &'a SessionRow,
        event: &'a HookEvent,
        action: AgentSessionAction<'a>,
    ) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            let Some(binding) = self.checked_binding(session.id).await? else {
                return Ok(());
            };
            use AgentSessionAction::*;
            match action {
                ComposerSubmitted => self.prompts.composer_submitted(binding, event).await?,
                BindTaskTurn => self.prompts.bind_task_turn(binding, event).await?,
                ClearBackgroundWaits => self.prompts.clear_background_waits(binding).await?,
                ObserveModel(model) => {
                    let model = self.models.resolve_model(event.source, model).await;
                    if let Some(model) = model {
                        self.rows
                            .update(
                                session.id,
                                HookSessionPatch {
                                    model: Some(&model),
                                    ..HookSessionPatch::default()
                                },
                            )
                            .await
                            .map_err(|_| unavailable())?;
                    }
                }
                RecordPromptMetadata { effort, .. } => {
                    self.rows
                        .update(
                            session.id,
                            HookSessionPatch {
                                reasoning_effort: Some(effort),
                                ..HookSessionPatch::default()
                            },
                        )
                        .await
                        .map_err(|_| unavailable())?;
                }
                EnsureNativeSubagent => {
                    count_inherited_tty_subagent(self.pool, session.id, None)
                        .await
                        .map_err(|_| unavailable())?;
                }
                ResetSubagents | AdjustSubagents(_) => {
                    if let Some(row) = start_row(session.clone()) {
                        update_variables(
                            self.pool,
                            &row,
                            &["subagent_count", "is_subagent"],
                            |variables| {
                                let count =
                                    subagent_count(variables.get("subagent_count"), &action);
                                variables.insert("subagent_count".into(), Value::from(count));
                                variables.insert("is_subagent".into(), Value::from(count > 0));
                                true
                            },
                        )
                        .await?;
                    }
                }
            }
            Ok(())
        })
    }
}

impl AgentTurns for NativeAgent<'_> {
    fn begin(
        &self,
        session: Uuid,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, Result<Option<TurnTransition>, HandlerError>> {
        Box::pin(async move {
            if self.checked_binding(session).await?.is_none() {
                return Ok(None);
            }
            begin_turn(self.pool, session, evidence, self.status.clone())
                .await
                .map(Some)
                .map_err(|_| unavailable())
        })
    }

    fn begin_replay(
        &self,
        session: Uuid,
        evidence: TurnEvidence,
        replay: KeylessBeginReplay,
    ) -> BoxFut<'_, Result<Option<TurnTransition>, HandlerError>> {
        Box::pin(async move {
            if self.checked_binding(session).await?.is_none() {
                return Ok(None);
            }
            begin_replayed_turn(self.pool, session, evidence, self.status.clone(), replay)
                .await
                .map(Some)
                .map_err(|_| unavailable())
        })
    }

    fn end(
        &self,
        session: Uuid,
        disposition: TurnDisposition,
        evidence: TurnEvidence,
    ) -> BoxFut<'_, Result<(), HandlerError>> {
        Box::pin(async move {
            if self.checked_binding(session).await?.is_some() {
                end_turn(
                    self.pool,
                    session,
                    disposition,
                    evidence,
                    None,
                    self.status.clone(),
                )
                .await
                .map_err(|_| unavailable())?;
            }
            Ok(())
        })
    }
}

/// The subagent counter after `action`, from its stored value: a non-integer stored value
/// counts as 0, the delta applies first, and the result clamps at 0, as Python's
/// `max(0, stored + delta)` does. A reset gives 0.
pub(crate) fn subagent_count(stored: Option<&Value>, action: &AgentSessionAction<'_>) -> i64 {
    let delta = match action {
        AgentSessionAction::AdjustSubagents(SubagentAdjustment::Increment) => 1,
        AgentSessionAction::AdjustSubagents(SubagentAdjustment::Decrement) => -1,
        _ => return 0,
    };
    stored
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .saturating_add(delta)
        .max(0)
}

fn unavailable() -> HandlerError {
    HandlerError::SeamUnavailable {
        message: "Scoped agent hook state is unavailable".into(),
    }
}
