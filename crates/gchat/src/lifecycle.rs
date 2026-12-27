//! Dormant lifecycle boundary for the native web-chat runtime.

use std::{future::Future, pin::Pin, time::Instant};

use gobby_sessions::approval_policy::AdmittedWrite;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

pub const WEB_CHAT_LIFECYCLE_OP: &str = "web_chat_lifecycle";

pub type LifecycleFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleEvent {
    SessionStart,
    BeforeAgent,
    BeforeTool,
    AfterTool,
    PlanPermissionRequest,
    ToolPermissionRequest,
    PreCompact,
    Stop,
    PlanResolutionNotification,
    SessionEnd,
    Interrupt,
    AskUserNotification,
    ToolApprovalNotification,
}

impl LifecycleEvent {
    /// Whether web chat owns this event for the runtime session's provider.
    pub fn is_owned_by_web_chat(self, session: &LifecycleSession) -> bool {
        // AGY's native hook ingress owns the managed events. Web chat still owns
        // its own teardown, interrupts and notification responses for that provider.
        !session.provider.eq_ignore_ascii_case("agy")
            || matches!(
                self,
                Self::SessionEnd
                    | Self::Interrupt
                    | Self::AskUserNotification
                    | Self::ToolApprovalNotification
            )
    }
}

#[derive(Serialize)]
pub struct LifecycleSession {
    pub session_id: Uuid,
    pub project_id: Option<Uuid>,
    pub project_path: Option<String>,
    pub provider: String,
    pub chat_mode: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LifecycleDecision {
    NoDecision,
    Response(Map<String, Value>),
    Blocked { reason: &'static str },
}

pub struct LifecyclePass {
    pub decision: LifecycleDecision,
    pub prompt_delivery: Option<PromptDelivery>,
    /// The write a blocking rule's plan write check or workspace check let through for this
    /// call. Only the rule engine sets it: no payload, tool input, variable or reply field
    /// reaches it.
    pub plan_write: Option<AdmittedWrite>,
}

/// Owned by one prompt attempt. Dropping it discards the reservation on a context reset.
#[must_use]
pub struct PromptDelivery {
    acknowledgement: Option<PromptAcknowledgement>,
}

impl PromptDelivery {
    pub fn new(
        session_id: Uuid,
        staged: Map<String, Value>,
        pending_message_ids: Vec<String>,
    ) -> Self {
        Self {
            acknowledgement: Some(PromptAcknowledgement {
                session_id,
                delivery_id: Uuid::new_v4(),
                staged,
                pending_message_ids,
            }),
        }
    }

    pub fn pending(&self) -> Option<&PromptAcknowledgement> {
        self.acknowledgement.as_ref()
    }

    /// Clear the reservation only after the operation confirms settlement.
    pub fn mark_acknowledged(&mut self) {
        self.acknowledgement = None;
    }
}

/// The receiver uses the stable session and delivery IDs to settle a receipt once,
/// including when it committed successfully but the first response timed out.
#[derive(Serialize)]
pub struct PromptAcknowledgement {
    pub session_id: Uuid,
    pub delivery_id: Uuid,
    pub staged: Map<String, Value>,
    pub pending_message_ids: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LifecycleError {
    Unavailable,
    Deadline,
    InvalidReply,
}

/// Implemented by the hook pipeline after the interim worker adapter is retired.
pub trait LifecyclePort: Send + Sync {
    fn evaluate<'a>(
        &'a self,
        session: &'a LifecycleSession,
        event: LifecycleEvent,
        data: Map<String, Value>,
        deadline: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass>;

    fn acknowledge_prompt<'a>(
        &'a self,
        delivery: &'a mut PromptDelivery,
        deadline: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>>;
}

/// The generation-scoped worker client owns framing, size limits and deadlines.
pub trait BoundedLifecycleOp: Send + Sync {
    fn invoke(
        &self,
        op: &'static str,
        params: Value,
        deadline: Instant,
    ) -> LifecycleFuture<'_, Result<Value, LifecycleError>>;
}

pub struct WorkerLifecycle<T> {
    op: T,
}

impl<T> WorkerLifecycle<T> {
    pub fn new(op: T) -> Self {
        Self { op }
    }
}

impl<T: BoundedLifecycleOp> LifecyclePort for WorkerLifecycle<T> {
    fn evaluate<'a>(
        &'a self,
        session: &'a LifecycleSession,
        event: LifecycleEvent,
        data: Map<String, Value>,
        deadline: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            if !event.is_owned_by_web_chat(session) {
                return without_prompt(LifecycleDecision::NoDecision);
            }

            // Move the tool data into the domain-op request without a second
            // encoding or a handshake-sized payload limit.
            let params = Value::Object(Map::from_iter([
                ("phase".into(), json!("evaluate")),
                ("session".into(), json!(session)),
                ("event".into(), json!(event)),
                ("data".into(), Value::Object(data)),
            ]));
            let reply = self
                .op
                .invoke(WEB_CHAT_LIFECYCLE_OP, params, deadline)
                .await;
            match reply.and_then(|reply| decode_pass(session.session_id, event, reply)) {
                Ok(pass) => pass,
                Err(_) if event == LifecycleEvent::BeforeTool => {
                    without_prompt(LifecycleDecision::Blocked {
                        reason: "Web-chat lifecycle evaluation failed. The tool did not run.",
                    })
                }
                Err(_) => without_prompt(LifecycleDecision::NoDecision),
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        delivery: &'a mut PromptDelivery,
        deadline: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            let Some(acknowledgement) = delivery.pending() else {
                return Ok(());
            };
            let params = serde_json::to_value(AcknowledgePrompt {
                phase: "acknowledge_prompt",
                acknowledgement,
            })
            .map_err(|_| LifecycleError::Unavailable)?;
            let reply = self
                .op
                .invoke(WEB_CHAT_LIFECYCLE_OP, params, deadline)
                .await?;
            if reply.get("acknowledged").and_then(Value::as_bool) != Some(true) {
                return Err(LifecycleError::InvalidReply);
            }
            delivery.mark_acknowledged();
            Ok(())
        })
    }
}

#[derive(Serialize)]
struct AcknowledgePrompt<'a> {
    phase: &'static str,
    #[serde(flatten)]
    acknowledgement: &'a PromptAcknowledgement,
}

#[derive(Deserialize)]
struct EvaluateReply {
    result: Value,
    prompt: Option<StagedPrompt>,
}

#[derive(Deserialize)]
struct StagedPrompt {
    staged: Map<String, Value>,
    pending_message_ids: Vec<String>,
}

fn decode_pass(
    session_id: Uuid,
    event: LifecycleEvent,
    reply: Value,
) -> Result<LifecyclePass, LifecycleError> {
    if !reply.is_object() {
        return Err(LifecycleError::InvalidReply);
    }
    let EvaluateReply { result, prompt } =
        serde_json::from_value(reply).map_err(|_| LifecycleError::InvalidReply)?;
    let result = match result {
        Value::Object(result) => result,
        Value::Null if prompt.is_none() => {
            return Ok(without_prompt(LifecycleDecision::NoDecision));
        }
        _ => return Err(LifecycleError::InvalidReply),
    };
    if !matches!(
        result.get("decision").and_then(Value::as_str),
        Some("allow" | "deny" | "ask" | "block" | "modify")
    ) || (prompt.is_some() && event != LifecycleEvent::BeforeAgent)
    {
        return Err(LifecycleError::InvalidReply);
    }

    Ok(LifecyclePass {
        decision: LifecycleDecision::Response(result),
        prompt_delivery: prompt.map(|prompt| {
            PromptDelivery::new(session_id, prompt.staged, prompt.pending_message_ids)
        }),
        plan_write: None,
    })
}

fn without_prompt(decision: LifecycleDecision) -> LifecyclePass {
    LifecyclePass {
        decision,
        prompt_delivery: None,
        plan_write: None,
    }
}
