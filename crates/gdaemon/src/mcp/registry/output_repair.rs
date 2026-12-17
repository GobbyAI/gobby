//! Dormant OpenAPI output repair for the native MCP reply path.

use serde_json::Value;

use crate::mcp_client::{McpOp, McpReply};

#[cfg(test)]
mod tests;

/// Output validation selected by the admitted template instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputValidation {
    Off,
    Strict,
    Repair(NullPolicy),
}

/// Treatment of unexpected nulls during repair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NullPolicy {
    Drop,
    Empty,
}

/// The admitted OpenAPI document indexed by tool name.
pub struct SchemaIndex;

impl SchemaIndex {
    pub fn new(_document: Value) -> Self {
        Self
    }
}

/// Applies the configured repair to one successful backend call-tool reply.
pub fn repair_reply(
    reply: McpReply,
    _op: McpOp,
    _tool: &str,
    _mode: OutputValidation,
    _index: Option<&SchemaIndex>,
) -> McpReply {
    reply
}
