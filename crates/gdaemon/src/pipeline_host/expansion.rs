//! Entry points for the dormant expansion completion reader and startup sweep.

use std::sync::Arc;

use gobby_agents::completion_wait::{
    CompletionRead, CompletionUnread, CompletionWaiter, DurableCompletion,
};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

pub(super) struct ExpansionReads;

impl CompletionRead for ExpansionReads {
    fn read(
        &self,
        _completion_id: Uuid,
    ) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>> {
        Box::pin(async { Ok(DurableCompletion::Missing) })
    }
}

/// Native startup entry point for stale expansion runs.
pub struct ExpansionCleanup;

impl ExpansionCleanup {
    /// Build the dormant cleanup with the startup lease pool and pipeline waiter.
    pub fn new(_pool: Arc<Pool>, _waiter: Arc<CompletionWaiter>) -> Self {
        Self
    }

    /// Run the startup sweep, returning the number of runs committed as failed.
    pub async fn run(&self) -> Result<usize, TransactionError> {
        Ok(0)
    }
}
