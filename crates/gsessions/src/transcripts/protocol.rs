use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::execution_chain::chain::CodexNestedExecOutcome;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct TokenUsage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct ParsedMessage {
    pub index: usize,
    pub role: String,
    pub content: Value,
    pub content_type: String,
    pub tool_name: Option<String>,
    pub tool_input: Option<Map<String, Value>>,
    pub tool_result: Option<Map<String, Value>>,
    pub timestamp: String,
    pub raw_json: Map<String, Value>,
    pub usage: Option<TokenUsage>,
    pub tool_use_id: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub message_id: Option<String>,
    pub source: Option<String>,
    pub source_ref: Option<String>,
    pub source_line: Option<usize>,
    pub context_used_tokens: Option<i64>,
    pub context_epoch_reset: bool,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct ParsedToolEvent {
    pub phase: String,
    pub call_id: Option<String>,
    pub server: Option<String>,
    pub tool: Option<String>,
    pub arguments: Map<String, Value>,
    pub timestamp: String,
    pub raw_json: Map<String, Value>,
    pub result: Option<Value>,
    pub error: Option<Value>,
    pub duration_ns: Option<i64>,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub enum TranscriptRecord {
    Message(ParsedMessage),
    ToolEvent(ParsedToolEvent),
    /// A hidden prompt that starts a new turn: the open message group ends here.
    GroupEnd,
}

#[derive(Debug, Default, PartialEq)]
pub struct ParseEvent {
    pub byte_offset: Option<u64>,
    pub raw_line_no: usize,
    pub parsed_index: usize,
    pub records: Vec<TranscriptRecord>,
    pub parser_safe: bool,
    pub codex_exec_outcomes: Vec<CodexNestedExecOutcome>,
    pub codex_mcp_calls: Vec<ParsedToolEvent>,
}

#[derive(Debug, PartialEq)]
pub struct ParsedAdjustment {
    pub parsed_index: usize,
    pub field: String,
    pub value: Value,
}
