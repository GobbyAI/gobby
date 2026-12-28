use serde_json::{Map, Value};

use crate::ws_config::ChatMode;
use crate::ws_turn::TurnChunk;

/// Ordered provider output. Transport identity comes from the active turn.
pub enum TurnEvent {
    Text(TurnChunk),
    Thinking(String),
    ToolCall(ToolCallEvent),
    ToolResult(ToolResultEvent),
    SessionInfo {
        updated_at: String,
    },
    SessionMode {
        provider_current_mode_id: String,
        mode: Option<ChatMode>,
    },
    SessionUsage(SessionUsage),
    AvailableCommands(Vec<AvailableCommand>),
}

/// A new tool call or an update to the same tool call ID.
pub struct ToolCallEvent {
    pub tool_call_id: String,
    pub tool_name: String,
    pub server_name: String,
    pub arguments: Map<String, Value>,
    pub status: Option<String>,
    pub tool_kind: Option<String>,
    pub locations: Option<Vec<Value>>,
    pub content_blocks: Option<Vec<Value>>,
    pub raw_output: Option<Value>,
}

impl ToolCallEvent {
    pub(super) fn display_status(&self) -> &str {
        self.status
            .as_deref()
            .filter(|status| !matches!(*status, "" | "pending_approval"))
            .unwrap_or("calling")
    }
}

/// A tool's result, distinct from a provider stream failure.
pub struct ToolResultEvent {
    pub tool_call_id: String,
    pub success: bool,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub locations: Option<Vec<Value>>,
    pub content_blocks: Option<Vec<Value>>,
    pub raw_output: Option<Value>,
}

/// Provider-reported context size and occupancy.
pub struct SessionUsage {
    pub size: Option<u64>,
    pub used: Option<u64>,
    pub cost: Option<Map<String, Value>>,
}

/// One available command from a provider's session.
pub struct AvailableCommand {
    pub name: String,
    pub description: String,
    pub input_hint: Option<String>,
}
