//! Shared tool names and argument decoding for AGY hook and stream records.

use serde_json::Value;

/// AGY tool aliases advertised by the hook adapter and used for display.
pub const TOOL_NAMES: &[(&str, &str)] = &[
    ("list_dir", "Ls"),
    ("run_command", "Bash"),
    ("view_file", "Read"),
    ("find_by_name", "Glob"),
    ("write_to_file", "Write"),
    ("replace_file_content", "Edit"),
    ("grep_search", "Grep"),
    ("call_mcp_tool", "mcp__gobby__call_tool"),
];

/// Map an AGY tool name before applying any transport-specific normalization.
pub fn tool_name(name: &str) -> &str {
    TOOL_NAMES
        .iter()
        .find_map(|&(from, to)| (from == name).then_some(to))
        .unwrap_or(name)
}

/// Decode JSON-encoded tool arguments, preserving malformed input for the caller.
pub fn decode_args(value: &Value) -> Value {
    match value {
        Value::String(text) => serde_json::from_str(text).unwrap_or_else(|_| value.clone()),
        _ => value.clone(),
    }
}
/// Shared ACP frame ceiling, also applied to the local AGY receipt transport.
pub const ACP_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Leave fifteen seconds for AGY's outer hook deadline after the inner handoff.
pub const ACP_GUARD_MAX_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);
