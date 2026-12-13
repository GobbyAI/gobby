//! The `agent_runs` row, field for field as `src/gobby/storage/agents/_models.py::AgentRun`
//! stores it. Derived values and HTTP projections belong to the row's readers.

use std::time::SystemTime;

use uuid::Uuid;

macro_rules! stored_spellings {
    ($kind:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        impl $kind {
            /// The exact spelling stored in the hub.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            /// Read a stored spelling, returning `None` for unknown text.
            pub fn parse(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

/// `AgentRunStatus` in `src/gobby/storage/agents/_constants.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Queued,
    Pending,
    Running,
    Success,
    Error,
    Timeout,
    Cancelled,
}

stored_spellings!(RunStatus {
    Queued => "queued",
    Pending => "pending",
    Running => "running",
    Success => "success",
    Error => "error",
    Timeout => "timeout",
    Cancelled => "cancelled",
});

/// `TerminalAction` in `src/gobby/storage/agents/_constants.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalAction {
    Complete,
    Fail,
    Timeout,
    Cancel,
}

stored_spellings!(TerminalAction {
    Complete => "complete",
    Fail => "fail",
    Timeout => "timeout",
    Cancel => "cancel",
});

/// One `agent_runs` row.
///
/// `terminal_reason` stays open text because its owners extend the set independently.
/// `resume_metadata_json` keeps SQL NULL (`None`) apart from a stored JSON null
/// (`Some(Value::Null)`).
#[derive(Debug, Clone, PartialEq)]
pub struct AgentRunRow {
    pub id: Uuid,
    pub parent_session_id: Uuid,
    pub machine_id: Uuid,
    pub provider: String,
    pub prompt: String,
    pub status: RunStatus,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
    pub child_session_id: Option<Uuid>,
    pub claimed_session_id: Option<Uuid>,
    pub workflow_name: Option<String>,
    pub agent_name: Option<String>,
    pub model: Option<String>,
    pub requested_reasoning_effort: Option<String>,
    pub effective_reasoning_effort: Option<String>,
    pub reasoning_required: bool,
    pub reasoning_status: String,
    pub reasoning_message: Option<String>,
    pub result: Option<String>,
    pub error: Option<String>,
    /// The stored tool-call count, or zero when absent.
    pub tool_calls_count: i64,
    /// The stored turn count, or zero when absent.
    pub turns_used: i64,
    pub started_at: Option<SystemTime>,
    pub completed_at: Option<SystemTime>,
    pub sdk_session_id: Option<String>,
    pub continuation_prompt: Option<String>,
    pub task_id: Option<Uuid>,
    pub pid: Option<i64>,
    pub terminal_id: Option<String>,
    pub worktree_id: Option<Uuid>,
    pub clone_id: Option<Uuid>,
    pub timeout_seconds: Option<f64>,
    pub terminal_reason: Option<String>,
    pub resume_metadata_json: Option<serde_json::Value>,
    pub capture_id: Option<String>,
    pub capture_revision: i64,
    pub pending_terminal_action: Option<TerminalAction>,
    pub pending_terminal_reason: Option<String>,
    pub termination_requested_at: Option<SystemTime>,
}
