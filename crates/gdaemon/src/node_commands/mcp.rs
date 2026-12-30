//! Node MCP payloads and replies. Frame versioning and dispatch belong to integration.

use crate::mcp_client::wire::{McpOp, McpReply, McpRequest, ServerSpec, Transport};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

#[derive(Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub struct McpRequestPayload(
    #[serde(deserialize_with = "StrictRequest::deserialize")] pub McpRequest,
);

// The node boundary rejects unknown fields while reusing the pool request type
// and leaving deserialization at existing pool entry points unchanged.
#[derive(Deserialize)]
#[serde(remote = "McpRequest", deny_unknown_fields)]
struct StrictRequest {
    call_id: String,
    op: McpOp,
    #[serde(with = "StrictServerSpec")]
    server: ServerSpec,
    tool: Option<String>,
    arguments: Option<Map<String, Value>>,
    uri: Option<String>,
    timeout_ms: u64,
}

#[derive(Deserialize)]
#[serde(remote = "ServerSpec", deny_unknown_fields)]
struct StrictServerSpec {
    id: String,
    transport: Transport,
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    runtime_hook: Option<String>,
    runtime_launch: Option<Value>,
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    connect_timeout_ms: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpCancelPayload {
    pub call_id: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum McpDisconnectPayload {
    Server { id: String },
    All { all: AllServers },
}

/// The explicit all-target marker has only the wire value `true`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(try_from = "bool", into = "bool")]
pub struct AllServers;

impl TryFrom<bool> for AllServers {
    type Error = &'static str;

    fn try_from(value: bool) -> Result<Self, Self::Error> {
        value.then_some(Self).ok_or("all must be true")
    }
}

impl From<AllServers> for bool {
    fn from(_: AllServers) -> Self {
        true
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpStatusPayload {}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpResult {
    pub mcp: McpReply,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpCancelResult {
    pub cancelled: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpDisconnectResult {
    pub mcp_disconnected: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpStatusResult {
    pub mcp_status: Vec<McpConnectionStatus>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpConnectionStatus {
    pub server_id: String,
    pub transport: Transport,
    pub connected: bool,
    pub in_flight: u64,
    pub failed_connects: u64,
}

#[cfg(test)]
mod tests;
