//! External MCP client: the connection [`Pool`] and its wire types.
//!
//! The pool runs the MCP protocol for fully resolved [`ServerSpec`]s. It keys each connection
//! by server id, and owns connect retry, the circuit, idle close and the `call_id` registry.
//! Nothing activates it yet.

pub mod wire;

use std::time::Duration;

pub use wire::{McpError, McpErrorCode, McpOp, McpReply, McpRequest, ServerSpec, Transport};

/// The pool's timing and bounds. [`PoolConfig::default`] is the production policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolConfig {
    /// The wait before each connect retry; its length is the retry count.
    pub connect_retry_delays: Vec<Duration>,
    /// Consecutive failed connects that open the circuit.
    pub circuit_threshold: u32,
    /// How long an open circuit refuses before one half-open probe.
    pub circuit_window: Duration,
    /// How long a connection with no request stays open.
    pub idle_timeout: Duration,
    /// How long a cancel for an unknown `call_id` is remembered.
    pub tombstone_ttl: Duration,
    /// The most tombstones kept; the oldest is evicted first.
    pub tombstone_cap: usize,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            connect_retry_delays: vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
            ],
            circuit_threshold: 3,
            circuit_window: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(300),
            tombstone_ttl: Duration::from_secs(600),
            tombstone_cap: 4096,
        }
    }
}

/// One server the pool has tried, as status reports it. It carries no spec value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionStatus {
    pub server_id: String,
    pub transport: Transport,
    pub connected: bool,
    pub in_flight: usize,
    /// Consecutive failed connects, counted before any retry wait; a connect resets it.
    pub failed_connects: u32,
}

/// The external-MCP connection pool.
pub struct Pool {
    config: PoolConfig,
}

impl Pool {
    pub fn new(config: PoolConfig) -> Self {
        Self { config }
    }

    /// Runs one request under its `call_id` and budget.
    pub async fn request(&self, request: McpRequest) -> McpReply {
        let _ = (&self.config, request);
        McpReply::Err(McpError::new(
            McpErrorCode::InvalidRequest,
            "the pool is not implemented",
        ))
    }

    /// Cancels `call_id`. True when it reached a registered call; otherwise it leaves a
    /// tombstone, or does nothing for a duplicate.
    pub fn cancel(&self, call_id: &str) -> bool {
        let _ = call_id;
        false
    }

    /// Closes the connection for one server, or every connection for `None`.
    pub async fn disconnect(&self, server_id: Option<&str>) {
        let _ = server_id;
    }

    /// Every pooled connection.
    pub fn status(&self) -> Vec<ConnectionStatus> {
        Vec::new()
    }

    /// Closes every connection and stops every server process.
    pub async fn shutdown(&self) {}
}
