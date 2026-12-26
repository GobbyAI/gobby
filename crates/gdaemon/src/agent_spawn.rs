//! The lease-scoped host for native agent spawn.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use tokio::time::Instant;
use uuid::Uuid;

use crate::hub_launch::composition::{AdmittedLaunch, LaunchReceipt};

/// Runtime effects used after spawn admits an attempt.
pub trait SpawnIo: Send + Sync {
    fn node_connected(&self, machine: Uuid) -> bool;

    fn launch<'a>(
        &'a self,
        launch: AdmittedLaunch<'a>,
        deadline: Instant,
    ) -> BoxFut<'a, LaunchReceipt>;

    fn health(&self, run: Uuid, terminal: Uuid) -> BoxFut<'_, TerminalHealth>;
}

/// A health probe distinguishes authoritative death from a missing answer.
pub enum TerminalHealth {
    Live,
    Uncertain,
    Dead { snapshot: Option<String> },
}

/// Shared native entry point for authenticated spawn callers in this daemon lifetime.
pub struct SpawnHost {
    pub(crate) pool: Arc<Pool>,
    pub(crate) machine: Uuid,
    pub(crate) io: Arc<dyn SpawnIo>,
    pub(crate) health_delay: Duration,
}

#[derive(Debug)]
pub enum SpawnError {
    Unavailable,
}

impl fmt::Display for SpawnError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => formatter.write_str("Native agent spawn is unavailable"),
        }
    }
}

impl std::error::Error for SpawnError {}

impl SpawnHost {
    pub fn new(
        pool: Arc<Pool>,
        machine: Uuid,
        io: Arc<dyn SpawnIo>,
        health_delay: Duration,
    ) -> Result<Self, SpawnError> {
        if !pool.capture_fence().is_armed_for(&pool) {
            return Err(SpawnError::Unavailable);
        }
        Ok(Self {
            pool,
            machine,
            io,
            health_delay,
        })
    }

    pub async fn spawn(&self, _: &ToolContext, _: Value) -> Result<Value, SpawnError> {
        // Compile-only scaffold for the test-first commit.
        let _ = (&self.pool, self.machine, &self.io, self.health_delay);
        Err(SpawnError::Unavailable)
    }
}
