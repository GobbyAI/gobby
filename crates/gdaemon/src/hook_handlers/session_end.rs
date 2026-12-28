use gobby_core::route_family::BoxFut;
use gobby_ingress::adapters::hook_types::SessionEndReason;
use gobby_ingress::handlers::session_end::{SessionEndStatus, classify_end_status};
use gobby_ingress::seams::HandlerError;
#[cfg(test)]
use gobby_workflows::event::HookEventType;
use gobby_workflows::event::{HookDecision, HookEvent, HookResponse, SessionSource};
use serde::Deserialize;
use serde::de::value::{Error as ValueError, StrDeserializer};
use serde_json::Value;
use uuid::Uuid;

/// Facts from the admitted session row and terminal/managed ingress gates.
pub struct SessionEndBinding {
    pub session_id: Uuid,
    pub source: SessionSource,
    pub session_type: String,
    pub previous_status: Option<String>,
    pub native_child: bool,
    pub live_cli: bool,
    pub hub_local: bool,
    pub spawned: bool,
    pub has_admitted_run: bool,
}

/// Terminal ownership read for the bound session only.
#[derive(Clone, Copy)]
pub struct SessionEndTerminal {
    pub id: Uuid,
    pub owned_by_gobby: bool,
    pub has_agent_run: bool,
}

/// Ordered effects on the binding held by this delivery's owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionEndStep<'a> {
    MarkRecentlyHandled,
    CancelSpawnedClear,
    ResetOperatorIdentity,
    SettleGracefulOwner,
    EnqueueAutoLink {
        cwd: Option<&'a str>,
    },
    CompleteAdmittedRun {
        attested_turns: Option<u32>,
    },
    UnbindEpicWorkspace,
    DeleteStepInstances,
    /// Stops transcript processing for the session, also after an earlier step's error.
    UnregisterProcessor,
    ReleasePlanningLocks,
    ReleaseTerminal {
        terminal_id: Uuid,
    },
    MarkTerminalExited {
        terminal_id: Uuid,
    },
    /// Only the end that expired the session dispatches its one summary, after the processor's
    /// last flush. A detached replay generates it before it answers, so it comes last.
    DispatchSummary,
}

/// What the scoped status write found under the session's row lock. It decides the later effects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionEndWrite {
    /// This end moved the status; `expired` when it ended the session.
    Applied {
        expired: bool,
    },
    Unchanged,
    AwaitingHandoff,
    AlreadyTerminal,
    NotFoundInScope,
    /// The write took longer than it may, so the end stops here and is replayed.
    TimedOut,
}

pub trait SessionEndPorts: Sync {
    /// The authenticated binding is supplied by ingress, without a payload lookup.
    fn binding(&self) -> Option<&SessionEndBinding>;
    fn apply<'a>(&'a self, step: SessionEndStep<'a>) -> BoxFut<'a, Result<(), HandlerError>>;
    /// `spawned_clear` ends a session that awaits its successor; any other end keeps it.
    fn write_status(
        &self,
        status: SessionEndStatus,
        spawned_clear: bool,
    ) -> BoxFut<'_, Result<SessionEndWrite, HandlerError>>;
    fn attested_turns(&self) -> BoxFut<'_, Result<u32, HandlerError>>;
    fn workflow_cleanup_available(&self) -> Result<bool, HandlerError>;
    fn live_terminal(&self) -> BoxFut<'_, Result<Option<SessionEndTerminal>, HandlerError>>;
}

pub async fn session_end(
    event: &mut HookEvent,
    ports: &impl SessionEndPorts,
) -> Result<HookResponse, HandlerError> {
    use SessionEndStep::*;

    let allow = HookResponse {
        decision: HookDecision::Allow,
        ..HookResponse::default()
    };
    let Some(binding) = ports.binding() else {
        return Ok(allow);
    };
    if binding.source != event.source || binding.native_child || binding.live_cli {
        return Ok(allow);
    }

    let reason = end_reason(event.data.get("reason"));
    let previous_status = binding.previous_status.as_deref();
    let status = classify_end_status(reason, Some(&binding.session_type), previous_status);
    let terminal_outcome = status.is_terminal_outcome();
    let spawned_clear = reason == SessionEndReason::Clear && binding.spawned;
    let reconcile_terminal = terminal_outcome && !spawned_clear;
    let session_id = binding.session_id;

    let settled: Result<Option<SessionEndWrite>, HandlerError> = async {
        ports.apply(MarkRecentlyHandled).await?;
        if reason == SessionEndReason::Clear {
            let step = if spawned_clear {
                CancelSpawnedClear
            } else {
                ResetOperatorIdentity
            };
            ports.apply(step).await?;
        }
        if matches!(
            reason,
            SessionEndReason::Exit | SessionEndReason::Logout | SessionEndReason::PromptInputExit
        ) {
            apply_best_effort(
                ports,
                session_id,
                "settle graceful owner",
                SettleGracefulOwner,
            )
            .await;
        }
        // The run's completion expires the session itself, so the write comes first and names
        // the one end that links and summarizes.
        let written = ports.write_status(status, spawned_clear).await.ok();
        match written {
            Some(SessionEndWrite::NotFoundInScope) => return Ok(written),
            Some(SessionEndWrite::TimedOut) => {
                // `Handler` would be answered as done; only this error keeps the hook queued.
                return Err(HandlerError::SeamUnavailable {
                    message: "the session status write timed out".into(),
                });
            }
            Some(SessionEndWrite::AlreadyTerminal) => {}
            None => {
                tracing::warn!(%session_id, operation = "write session status", "SessionEnd effect failed");
            }
            Some(_) => {
                let cwd = event.data.get("cwd").and_then(Value::as_str);
                apply_best_effort(
                    ports,
                    session_id,
                    "enqueue auto-link",
                    EnqueueAutoLink { cwd },
                )
                .await;
            }
        }

        if reconcile_terminal {
            if binding.has_admitted_run {
                let attested_turns = if binding.hub_local {
                    None
                } else {
                    Some(ports.attested_turns().await.unwrap_or_else(|_| {
                        tracing::warn!(%session_id, "SessionEnd could not read attested turns");
                        0
                    }))
                };
                apply_best_effort(
                    ports,
                    session_id,
                    "complete admitted run",
                    CompleteAdmittedRun { attested_turns },
                )
                .await;
            }
            apply_best_effort(
                ports,
                session_id,
                "unbind epic workspace",
                UnbindEpicWorkspace,
            )
            .await;
        }
        if terminal_outcome && ports.workflow_cleanup_available()? {
            apply_best_effort(
                ports,
                session_id,
                "delete step instances",
                DeleteStepInstances,
            )
            .await;
        }
        Ok(written)
    }
    .await;
    apply_best_effort(
        ports,
        session_id,
        "unregister the transcript processor",
        UnregisterProcessor,
    )
    .await;
    let written = settled?;
    if written == Some(SessionEndWrite::NotFoundInScope) {
        return Ok(allow);
    }
    apply_best_effort(
        ports,
        session_id,
        "release planning locks",
        ReleasePlanningLocks,
    )
    .await;

    if reconcile_terminal {
        match ports.live_terminal().await {
            Ok(Some(terminal)) => {
                let terminal_id = terminal.id;
                let step = if terminal.owned_by_gobby && !terminal.has_agent_run {
                    ReleaseTerminal { terminal_id }
                } else {
                    MarkTerminalExited { terminal_id }
                };
                apply_best_effort(ports, session_id, "reconcile terminal", step).await;
            }
            Ok(None) => {}
            Err(_) => tracing::warn!(%session_id, "SessionEnd could not read the live terminal"),
        }
    }
    if written == Some(SessionEndWrite::Applied { expired: true }) {
        apply_best_effort(ports, session_id, "dispatch summary", DispatchSummary).await;
    }
    Ok(allow)
}

pub(crate) fn end_reason(value: Option<&Value>) -> SessionEndReason {
    let Some(reason) = value.and_then(Value::as_str) else {
        return SessionEndReason::Other;
    };
    if reason.trim().eq_ignore_ascii_case("shutdown") {
        return SessionEndReason::Exit;
    }
    SessionEndReason::deserialize(StrDeserializer::<ValueError>::new(reason))
        .unwrap_or(SessionEndReason::Other)
}

async fn apply_best_effort(
    ports: &impl SessionEndPorts,
    session_id: Uuid,
    operation: &'static str,
    step: SessionEndStep<'_>,
) {
    if ports.apply(step).await.is_err() {
        tracing::warn!(%session_id, operation, "SessionEnd effect failed");
    }
}

#[cfg(test)]
#[path = "session_end/tests.rs"]
mod tests;
