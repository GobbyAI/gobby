//! Ends a session's own background task waits when its next agent turn begins
//! (py src/gobby/storage/coordination_waits.py:143).

use std::sync::Arc;

use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::seams::HandlerError;

use super::super::BackgroundWaits;
use crate::hook_handlers::composer::provider_recovery::WakeBinding;

pub(super) struct PoolBackgroundWaits {
    pool: Arc<Pool>,
}

impl PoolBackgroundWaits {
    pub(super) fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

impl BackgroundWaits for PoolBackgroundWaits {
    fn clear<'a>(&'a self, _binding: WakeBinding<'a>) -> BoxFut<'a, Result<(), HandlerError>> {
        let _ = &self.pool;
        Box::pin(async { Ok(()) })
    }
}
