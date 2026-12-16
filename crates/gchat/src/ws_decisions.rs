//! Dormant WebSocket claims for pending chat decisions.

use std::sync::Arc;

use gobby_core::admission::Caller;
use gobby_core::family::websocket::{WsClaim, WsSchedule};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};

use crate::ws_config::ChatMode;
use crate::ws_heartbeat::ChatRuntime;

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
    pub project_id: &'a str,
    pub session_id: &'a str,
    pub conversation_id: Option<&'a str>,
    pub decision: ChatDecision<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecisionOutcome {
    Quiet,
    ModeChanged(ChatMode),
}

#[derive(Debug)]
pub struct DecisionError {
    pub code: &'static str,
    pub message: String,
}

/// Resolve the exact pending interaction once, with authority checked at effect time.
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
}
