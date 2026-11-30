//! PostgreSQL fence between handoff staging and daemon shutdown.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use gobby_core::postgres_pool::Pool;

use super::ports::{GuardRefusal, HandoffGuard, HandoffGuardPort};

pub struct PgHandoffGuard;

impl PgHandoffGuard {
    pub fn new(_pool: Arc<Pool>) -> Self {
        Self
    }
}

impl HandoffGuardPort for PgHandoffGuard {
    fn try_guard(&self, _machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>> {
        Box::pin(async { Err(GuardRefusal::Unavailable) })
    }
}
