//! PostgreSQL blocker counts for cooperative lease handoff.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use gobby_core::postgres_pool::Pool;

use super::ports::{BlockerCounts, Blockers, PortUnavailable};

pub struct PgBlockerCounts;

impl PgBlockerCounts {
    pub fn new(_pool: Arc<Pool>) -> Self {
        Self
    }
}

impl BlockerCounts for PgBlockerCounts {
    fn counts(&self, _machine_id: &str) -> BoxFuture<'_, Result<Blockers, PortUnavailable>> {
        Box::pin(async { Err(PortUnavailable) })
    }
}
