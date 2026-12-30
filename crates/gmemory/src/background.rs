//! Memory background passes shared by the native scheduler and parity tests.

use std::time::Duration;

use gobby_core::{
    family::{FamilyContext, LeaseState},
    postgres_pool::FenceCapture,
    recovery_step::RecoveryProgress,
};

use crate::{
    graph::GraphQueue,
    projection_repair::{SLOT, retry_graph_scopes},
    store::{MemoryStore, Result as StoreResult, StoreError},
};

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
    let retry = match reconcile(context).await {
        Ok(retry) => retry,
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

async fn reconcile(context: &FamilyContext) -> StoreResult<bool> {
    let Some(pool) = context.serve_pool() else {
        return Ok(false);
    };
    let capture = match FenceCapture::current_for(&pool) {
        Some(capture) => capture,
        None if FenceCapture::current().is_some() => {
            return Err(StoreError::Projection(
                "Memory reconciliation has a foreign pool capture",
            ));
        }
        None => pool.capture_fence(),
    };
    let store = MemoryStore::new(pool, context.clone());
    capture
        .scope(async {
            let retry_graph = retry_graph_scopes(&store, context).await?;
            let report = GraphQueue::reconcile_applied(context).await?;
            let retry_vectors = report["qdrant"]["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty());
            Ok(retry_graph || retry_vectors)
        })
        .await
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
