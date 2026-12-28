//! Memory background passes shared by the native scheduler and parity tests.

use std::time::Duration;

use gobby_core::{
    family::{FamilyContext, LeaseState},
    recovery_step::RecoveryProgress,
};

use crate::{graph::GraphQueue, projection_repair::SLOT};

// Match src/gobby/runner_maintenance_recurring.py::memory_reconcile_loop.
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const RECONCILE_RETRY: Duration = Duration::from_secs(5 * 60);

/// Runs one graph queue pass through the Memory recovery and lease admission gate.
///
/// The pass runs only when the current spawn's recovery has published the projection repair as
/// succeeded and the lease is active. A context without recovery progress never admits a pass.
pub async fn run_graph_queue(
    context: &FamilyContext,
    queue: &GraphQueue,
) -> Result<usize, &'static str> {
    if !admits_background_pass(context) {
        return Ok(0);
    }
    queue.run_once().await
}

/// Runs one reconcile pass and returns its next delay if admitted.
pub async fn run_reconcile(
    context: &FamilyContext,
    interval: Option<Duration>,
) -> Option<Duration> {
    if !admits_background_pass(context) {
        return None;
    }
    let interval = interval.unwrap_or(RECONCILE_INTERVAL);
    let retry = match GraphQueue::reconcile_applied(context).await {
        Ok(report) => report["qdrant"]["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        Err(_) => {
            tracing::warn!("Memory reconciliation pass failed");
            true
        }
    };
    // Python caps the retry delay so a short configured interval stays short.
    Some(if retry {
        interval.min(RECONCILE_RETRY)
    } else {
        interval
    })
}

#[doc(hidden)]
pub use run_graph_queue as run_graph_queue_fixture;
#[doc(hidden)]
pub use run_reconcile as run_reconcile_fixture;

fn admits_background_pass(context: &FamilyContext) -> bool {
    context.lease_state() == Some(LeaseState::Active)
        && context
            .extension::<RecoveryProgress>()
            .is_some_and(|progress| progress.current().succeeded.contains(&SLOT))
}
