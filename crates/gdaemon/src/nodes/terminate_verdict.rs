//! Dormant verdict for a remote node's termination request.

use chrono::{DateTime, Utc};
use gobby_agents::runs::TerminalAction;
use uuid::Uuid;

use crate::node_commands::TerminateBody;

pub struct TerminationRun<'a> {
    pub id: Uuid,
    pub provider: &'a str,
    pub model: Option<&'a str>,
    pub agent_name: Option<&'a str>,
    pub child_session_id: Option<Uuid>,
    pub terminal_id: Option<&'a str>,
    pub pid: Option<i64>,
    pub started_at: Option<DateTime<Utc>>,
    pub timeout_seconds: Option<f64>,
    pub turns_used: i64,
    pub tool_calls_count: i64,
}

pub struct TerminationSession<'a> {
    pub id: Uuid,
    pub external_id: &'a str,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub last_activity: Option<DateTime<Utc>>,
    pub context_injected: bool,
    pub message_count: i32,
    pub turn_count: i32,
    pub tool_call_count: i32,
    pub transcript_path: Option<&'a str>,
    pub transcript_processed: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TerminationVerdict {
    Retry,
    DoNothing,
    End {
        action: TerminalAction,
        reason: String,
    },
}

pub fn classify_termination(
    _body: &TerminateBody,
    _run: &TerminationRun<'_>,
    _session: Option<&TerminationSession<'_>>,
    _now: DateTime<Utc>,
    _init_timeout_seconds: u64,
) -> TerminationVerdict {
    TerminationVerdict::Retry
}
