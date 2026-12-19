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
    fn clear<'a>(&'a self, binding: WakeBinding<'a>) -> BoxFut<'a, Result<(), HandlerError>> {
        Box::pin(async move {
            // The prompt is the provider's completion notification or the operator, so the turn
            // is already live: mark the outcome delivered so no wake lands in it.
            self.pool
                .transaction(None, async |txn| -> anyhow::Result<()> {
                    txn.execute(
                        "UPDATE coordination_waits SET outcome = 'cancelled', \
                         completed_at = clock_timestamp(), delivered_at = clock_timestamp() \
                         WHERE waiter_session_id = $1 AND owner_session_id = waiter_session_id \
                         AND outcome = 'waiting'",
                        &[&binding.session],
                    )
                    .await?;
                    Ok(())
                })
                .await
                .map_err(|_| unavailable())
        })
    }
}

fn unavailable() -> HandlerError {
    HandlerError::SeamUnavailable {
        message: "Background task waits are unavailable".into(),
    }
}
