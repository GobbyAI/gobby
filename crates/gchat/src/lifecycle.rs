//! Dormant lifecycle boundary for the native web-chat runtime.

use std::{future::Future, pin::Pin, time::Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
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
    WorkerResult(Map<String, Value>),
    Blocked,
}

pub struct LifecyclePass {
    pub decision: LifecycleDecision,
    pub prompt_delivery: Option<PromptDelivery>,
}

/// Owned by one prompt attempt. Dropping it discards the reservation on a context reset.
#[must_use]
pub struct PromptDelivery {
    pub(crate) acknowledgement: Option<PromptAcknowledgement>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct PromptAcknowledgement {
    pub(crate) session_id: Uuid,
    pub(crate) delivery_id: Uuid,
    pub(crate) staged: Map<String, Value>,
    pub(crate) pending_message_ids: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WorkerLifecycleError {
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
    ) -> LifecycleFuture<'a, Result<(), WorkerLifecycleError>>;
}

/// The generation-scoped worker client owns framing, size limits and deadlines.
pub trait BoundedLifecycleOp: Send + Sync {
    fn invoke(
        &self,
        op: &'static str,
        params: Value,
        deadline: Instant,
    ) -> LifecycleFuture<'_, Result<Value, WorkerLifecycleError>>;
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
        _session: &'a LifecycleSession,
        _event: LifecycleEvent,
        _data: Map<String, Value>,
        _deadline: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        let _ = &self.op;
        Box::pin(async {
            LifecyclePass {
                decision: LifecycleDecision::NoDecision,
                prompt_delivery: None,
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        delivery: &'a mut PromptDelivery,
        _deadline: Instant,
    ) -> LifecycleFuture<'a, Result<(), WorkerLifecycleError>> {
        Box::pin(async {
            let _ = delivery.acknowledgement.take();
            Ok(())
        })
    }
}
