//! The ports `GET /api/admin/status` composes from other chunks.
//!
//! Each port is bound by inserting an `Arc<dyn Port>` into the family context's
//! extensions. An unbound port leaves the block to Python's own status reply until the
//! activation that binds it, and with no reply the block takes Python's empty default.

use std::collections::BTreeMap;

use serde_json::Value;
use uuid::Uuid;

/// The code index BM25 start verification, which CIX-2 binds at its activation
/// (`src/gobby/servers/routes/admin/_health.py:272-279`).
///
/// When bound, its answer is `postgres.code_index.verification` as given: `None` is
/// JSON `null`, with no fallback to Python's reply. A verification object whose
/// `healthy` is falsy (Python truthiness) marks `postgres.code_index.healthy` false, as Python does.
pub trait CodeIndexVerification: Send + Sync {
    /// The start verification record, or `None` when none was recorded.
    fn verification(&self) -> Option<Value>;
}

/// The generation endpoint health rows, which AI-1C's coordinator binds
/// (`src/gobby/servers/routes/admin/_health.py:705-706`).
///
/// When bound, its rows are `generation_endpoints` as given.
pub trait GenerationEndpoints: Send + Sync {
    /// The endpoint health rows, in the coordinator's order.
    fn snapshot(&self) -> Vec<Value>;
}

/// The live connections of the external MCP servers. Configuration and tool counts stay in
/// the hub.
pub trait ExternalMcpStatus: Send + Sync {
    /// Connection state by stored server ID; a server never tried has no entry.
    fn connections(&self) -> BTreeMap<Uuid, McpConnection>;
}

/// Tool counts by internal MCP server name from the attached owners.
pub struct InternalMcpStatus(pub Box<dyn Fn() -> BTreeMap<String, i64> + Send + Sync>);

/// What is known of one server's connection. It carries no text of a peer.
#[derive(Clone, Copy, Debug, Default)]
pub struct McpConnection {
    pub connected: bool,
    /// The last attempt was refused before connecting: a secret or an authorization is missing.
    pub needs_configuration: bool,
    pub failed_connects: u32,
}

impl McpConnection {
    /// Python's connection state name.
    pub fn state(self) -> &'static str {
        match self {
            Self {
                connected: true, ..
            } => "connected",
            Self {
                needs_configuration: true,
                ..
            } => "needs_configuration",
            Self {
                failed_connects: 0, ..
            } => "disconnected",
            _ => "failed",
        }
    }

    /// Python's health name, from its thresholds of three and five failures.
    pub fn health(self) -> &'static str {
        match self {
            Self {
                connected: true, ..
            } => "healthy",
            Self {
                needs_configuration: true,
                ..
            } => "unknown",
            Self {
                failed_connects: 5..,
                ..
            } => "unhealthy",
            Self {
                failed_connects: 3..,
                ..
            } => "degraded",
            _ => "unknown",
        }
    }
}
