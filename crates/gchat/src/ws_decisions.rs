//! Dormant WebSocket claims for pending chat decisions.

use std::sync::Arc;

use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaim, WsConnection, WsConnectionId, WsFrame, WsHandlerError, WsSchedule,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};

use crate::lifecycle::LifecycleEvent;
use crate::ws_config::{ChatMode, ConfigTarget};
use crate::ws_heartbeat::{ChatRuntime, caller_permits};
use crate::ws_turn::TurnIdentity;

pub(crate) const fn decision_claim(message_type: &'static str) -> WsClaim {
    WsClaim {
        message_type,
        schedule: |_| WsSchedule::OnLoop,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolDecision {
    Approve,
    ApproveAlways,
    Reject,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanDecision<'a> {
    Approve { option_id: Option<&'a str> },
    SelectOption { option_id: &'a str },
    RequestChanges { feedback: Option<&'a str> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatDecision<'a> {
    Answer {
        tool_call_id: &'a str,
        answers: &'a Map<String, Value>,
    },
    Tool {
        tool_call_id: &'a str,
        decision: ToolDecision,
    },
    Plan {
        tool_call_id: Option<&'a str>,
        decision: PlanDecision<'a>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecisionRequest<'a> {
    pub connection_id: WsConnectionId,
    pub project_id: &'a str,
    pub session_id: &'a str,
    pub conversation_id: Option<&'a str>,
    pub decision: ChatDecision<'a>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecisionOutcome {
    NotPending,
    Quiet,
    PlanResolved { mode: ChatMode, notify_client: bool },
    AttachedDispatched { option_id: String },
}

#[derive(Debug)]
pub struct DecisionError {
    pub code: &'static str,
    pub message: String,
}

/// Check authority and consume the exact pending interaction atomically.
/// For an attached target, recheck the connection's binding before applying a decision.
pub trait DecisionHost: Send + Sync {
    fn resolve<'a>(
        &'a self,
        caller: &'a Caller,
        request: DecisionRequest<'a>,
    ) -> BoxFut<'a, Result<DecisionOutcome, DecisionError>>;
}

impl ChatRuntime {
    pub fn with_decision_host(mut self, host: Arc<dyn DecisionHost>) -> Self {
        self.decision_host = Some(host);
        self
    }

    pub(crate) async fn handle_decision(
        &self,
        connection: &WsConnection,
        kind: &str,
        frame: &Value,
    ) -> Option<Result<(), WsHandlerError>> {
        if !matches!(
            kind,
            "ask_user_response" | "tool_approval_response" | "plan_approval_response"
        ) {
            return None;
        }
        let response = match self.resolve_decision(connection, kind, frame).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return Some(Ok(())),
            Err(error) => json!({"type":"error","code":error.code,"message":error.message}),
        };
        Some(
            connection
                .sender
                .send(WsFrame::Text(response.to_string()))
                .await
                .map_err(|_| WsHandlerError),
        )
    }

    async fn resolve_decision(
        &self,
        connection: &WsConnection,
        kind: &str,
        frame: &Value,
    ) -> Result<Option<Value>, DecisionError> {
        let target = if kind == "plan_approval_response" {
            if frame
                .get("target_session_id")
                .is_some_and(|value| !value.is_null() && !value.is_string())
            {
                return Err(DecisionError {
                    code: "INVALID_TARGET_SESSION_ID",
                    message: "plan_approval_response target_session_id must be a string".into(),
                });
            }
            field(frame, "target_session_id")
        } else {
            None
        };
        let empty_answers = Map::new();
        let Some(decision) = parse_decision(kind, frame, &empty_answers) else {
            if target.is_some() {
                return Err(invalid_attached_decision());
            }
            return Ok(None);
        };
        let Some(host) = &self.decision_host else {
            return Ok(None);
        };
        if let Some(target) = target {
            return self
                .resolve_attached_plan(host.as_ref(), connection, frame, target, decision)
                .await;
        }
        let Some(conversation_id) = field(frame, "conversation_id") else {
            return Ok(None);
        };
        let _configuration_guard = if matches!(decision, ChatDecision::Plan { .. }) {
            Some(
                self.configuration_lock(&ConfigTarget::Conversation(conversation_id.into()))
                    .lock_owned()
                    .await,
            )
        } else {
            None
        };
        let Some(live) = self.conversation(conversation_id) else {
            return Ok(None);
        };
        if !permits(
            &connection.caller,
            frame,
            &live.project_id,
            &live.session_id,
        ) {
            return Ok(None);
        }
        let outcome = host
            .resolve(
                &connection.caller,
                DecisionRequest {
                    connection_id: connection.id,
                    conversation_id: Some(conversation_id),
                    project_id: &live.project_id,
                    session_id: &live.session_id,
                    decision,
                },
            )
            .await?;
        if outcome == DecisionOutcome::NotPending {
            return Ok(None);
        }
        let target = TurnIdentity {
            conversation_id: conversation_id.to_owned(),
            project_id: live.project_id.clone(),
            session_id: live.session_id.clone(),
        };
        let (
            ChatDecision::Plan {
                tool_call_id,
                decision,
            },
            DecisionOutcome::PlanResolved {
                mode,
                notify_client,
            },
        ) = (decision, outcome)
        else {
            if let Some((event, data)) = answered(decision) {
                self.notify_lifecycle(&target, event, data).await;
            }
            return Ok(None);
        };
        let effective_mode = {
            let mut state = self.state();
            let Some((current, config)) = state.conversations.get_mut(conversation_id) else {
                return Ok(None);
            };
            if current.project_id != live.project_id || current.session_id != live.session_id {
                return Ok(None);
            }
            config.mode = mode;
            state.effective_mode(conversation_id, mode)
        };
        // The plan wait resolves once the decision is accepted; AGY's native hook ingress owns
        // it (Python plan_approval.py:76-96).
        let resolution = match decision {
            PlanDecision::RequestChanges { .. } => "abandoned",
            _ => "resumed",
        };
        self.notify_lifecycle(
            &target,
            LifecycleEvent::PlanResolutionNotification,
            json!({
                "interaction_id": format!("plan:{}", tool_call_id.unwrap_or("review")),
                "_gobby_wait_resolution": resolution,
            }),
        )
        .await;
        if !notify_client {
            return Ok(None);
        }
        let reason = match decision {
            PlanDecision::RequestChanges { .. } => "plan_changes_requested",
            _ => "plan_approved",
        };
        Ok(Some(json!({
            "type":"mode_changed","conversation_id":conversation_id,"mode":effective_mode.as_str(),"reason":reason,
        })))
    }

    async fn resolve_attached_plan(
        &self,
        host: &dyn DecisionHost,
        connection: &WsConnection,
        frame: &Value,
        target: &str,
        decision: ChatDecision<'_>,
    ) -> Result<Option<Value>, DecisionError> {
        let lock = self.configuration_lock(&ConfigTarget::AttachedSession(target.into()));
        let _configuration_guard = lock.lock().await;
        let Some(binding) = self.observed_session(connection.id).filter(|row| {
            row.session_id == target && permits(&connection.caller, frame, &row.project_id, target)
        }) else {
            return Err(DecisionError {
                code: "FORBIDDEN",
                message: "Plan decision is outside the caller's attached session".into(),
            });
        };
        let action = match decision {
            ChatDecision::Plan {
                decision: PlanDecision::Approve { option_id: Some(_) },
                ..
            } => "approve",
            ChatDecision::Plan {
                decision: PlanDecision::RequestChanges { .. },
                ..
            } => "request_changes",
            _ => return Err(invalid_attached_decision()),
        };
        let outcome = host
            .resolve(
                &connection.caller,
                DecisionRequest {
                    connection_id: connection.id,
                    project_id: &binding.project_id,
                    session_id: &binding.session_id,
                    conversation_id: None,
                    decision,
                },
            )
            .await?;
        let DecisionOutcome::AttachedDispatched { option_id } = outcome else {
            return Ok(None);
        };
        Ok(Some(json!({
            "type":"plan_approval_dispatched","target_session_id":target,"decision":action,"option_id":option_id,"ok":true,
        })))
    }
}

/// The notification an accepted answer or tool approval resolves, with its data
/// (Python _interaction_responses.py:46, :72).
fn answered(decision: ChatDecision<'_>) -> Option<(LifecycleEvent, Value)> {
    match decision {
        ChatDecision::Answer { tool_call_id, .. } => Some((
            LifecycleEvent::AskUserNotification,
            json!({"tool_use_id": tool_call_id, "_gobby_wait_resolution": "resumed"}),
        )),
        ChatDecision::Tool {
            tool_call_id,
            decision,
        } => {
            let decision = match decision {
                ToolDecision::Approve => "approve",
                ToolDecision::ApproveAlways => "approve_always",
                ToolDecision::Reject => "reject",
            };
            Some((
                LifecycleEvent::ToolApprovalNotification,
                json!({
                    "tool_use_id": tool_call_id, "decision": decision,
                    "_gobby_wait_resolution": "resumed",
                }),
            ))
        }
        ChatDecision::Plan { .. } => None,
    }
}

fn invalid_attached_decision() -> DecisionError {
    DecisionError {
        code: "INVALID_PLAN_DECISION",
        message:
            "Attached plan approval requires a recognized decision and an explicit approval option"
                .into(),
    }
}

fn field<'a>(frame: &'a Value, key: &str) -> Option<&'a str> {
    frame
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn permits(caller: &Caller, frame: &Value, project: &str, session: &str) -> bool {
    field(frame, "project_id").is_none_or(|selector| selector == project)
        && caller_permits(caller, Some(project), Some(session))
}

fn parse_decision<'a>(
    kind: &str,
    frame: &'a Value,
    empty_answers: &'a Map<String, Value>,
) -> Option<ChatDecision<'a>> {
    let tool_call_id = field(frame, "tool_call_id");
    let decision = field(frame, "decision");
    match kind {
        "ask_user_response" => Some(ChatDecision::Answer {
            tool_call_id: tool_call_id?,
            answers: match frame.get("answers") {
                Some(value) => value.as_object()?,
                None => empty_answers,
            },
        }),
        "tool_approval_response" => Some(ChatDecision::Tool {
            tool_call_id: tool_call_id?,
            decision: match decision {
                Some("approve") => ToolDecision::Approve,
                Some("approve_always") => ToolDecision::ApproveAlways,
                _ => ToolDecision::Reject,
            },
        }),
        "plan_approval_response" => {
            if frame
                .get("tool_call_id")
                .is_some_and(|value| !value.is_null() && tool_call_id.is_none())
            {
                return None;
            }
            let option_id = field(frame, "option_id");
            let decision = match decision {
                Some("request_changes") => PlanDecision::RequestChanges {
                    feedback: field(frame, "feedback"),
                },
                Some("approve") => PlanDecision::Approve { option_id },
                _ => PlanDecision::SelectOption {
                    option_id: option_id?,
                },
            };
            Some(ChatDecision::Plan {
                tool_call_id,
                decision,
            })
        }
        _ => None,
    }
}
