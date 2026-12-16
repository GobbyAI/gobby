//! Dormant Memory background fixture entry points.

use std::time::Duration;

use gobby_core::{
    family::{FamilyContext, LeaseState},
    recovery_step::RecoveryProgress,
};

use crate::{graph::GraphQueue, projection_repair::SLOT};

/// Runs one fixture pass through the Memory recovery and lease admission gate.
///
/// The pass runs only when the current spawn's recovery has published the projection repair as
/// succeeded and the lease is active. A context without recovery progress never admits a pass.
#[doc(hidden)]
pub async fn run_graph_queue_fixture(
    context: &FamilyContext,
    queue: &GraphQueue,
) -> Result<usize, &'static str> {
    let repaired = context
        .extension::<RecoveryProgress>()
        .is_some_and(|progress| progress.current().succeeded.contains(&SLOT));
    if !repaired || context.lease_state() != Some(LeaseState::Active) {
        return Ok(0);
    }
    queue.run_once().await
}

/// Runs one reconcile fixture pass and returns its next delay if admitted.
#[doc(hidden)]
pub async fn run_reconcile_fixture(
    _context: &FamilyContext,
    _interval: Option<Duration>,
) -> Option<Duration> {
    None
}
