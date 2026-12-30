use crate::mcp_client::wire::{McpReply, McpRequest, Transport};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub struct McpRequestPayload(pub McpRequest);

#[derive(Debug, Deserialize, Serialize)]
pub struct McpCancelPayload {
    pub call_id: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum McpDisconnectPayload {
    Server { id: String },
    All { all: bool },
}

#[derive(Debug, Deserialize, Serialize)]
pub struct McpStatusPayload {}

#[derive(Debug, Deserialize, Serialize)]
pub struct McpResult {
    pub mcp: McpReply,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct McpCancelResult {
    pub cancelled: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct McpDisconnectResult {
    pub mcp_disconnected: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct McpStatusResult {
    pub mcp_status: Vec<McpConnectionStatus>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct McpConnectionStatus {
    pub server_id: String,
    pub transport: Transport,
    pub connected: bool,
    pub in_flight: u64,
    pub failed_connects: u64,
}

#[cfg(test)]
mod tests;
