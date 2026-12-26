//! Dormant coordination wait adapter shapes for the tests-first run.

use std::sync::Arc;

use gobby_agents::messaging::WakeDispatcher;
use gobby_core::mcp::{ToolFamily, ToolServer};
use gobby_core::postgres_pool::{Pool, TransactionError};
use tokio::task::JoinError;
use uuid::Uuid;

struct EmptyFamily;

impl ToolFamily for EmptyFamily {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            "gobby-agents",
            "Agent spawning - start, monitor, and manage subagents",
            Vec::new(),
        )
    }
}

pub fn candidate_family(_pool: Arc<Pool>) -> Box<dyn ToolFamily> {
    Box::new(EmptyFamily)
}

pub struct DeliveryWorker;

impl DeliveryWorker {
    pub fn start(
        _pool: Arc<Pool>,
        _machine: Uuid,
        _dispatcher: Arc<dyn WakeDispatcher>,
    ) -> Result<Self, TransactionError> {
        Ok(Self)
    }

    pub async fn shutdown(self) -> Result<(), JoinError> {
        Ok(())
    }

    pub async fn join(self) -> Result<(), JoinError> {
        Ok(())
    }
}
