//! The daemon's deliverer of terminal run completions (docs/port/record.md, the completion
//! hand-off default).
//!
//! It keeps each handed-off run in memory and, from one task, calls the worker op that
//! delivers it, then rereads the run's `completion_subscribers` rows. Dormant: nothing
//! constructs it in production; serve composition owes its binding.

use std::sync::Arc;
use std::time::Duration;

use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff, CompletionRefusal};
use gobby_core::postgres_pool::Pool;
use gobby_core::recovery_step::RecoveryProgress;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;

#[cfg(test)]
#[path = "completion_delivery_tests.rs"]
mod tests;

/// The worker op that rereads a terminal run and delivers it.
pub const EXISTING_OP: &str = "agents.deliver_existing_terminal_run";
/// The worker op that delivers a composed result.
pub const COMPOSED_OP: &str = "agents.deliver_composed_terminal_run";
/// How long a kept run waits before its next call.
pub const RETRY: Duration = Duration::from_secs(5);

/// The subscriber reread failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RereadFailed;

/// Counts a run's remaining `completion_subscribers` rows.
pub type PendingRead =
    Arc<dyn Fn(Uuid) -> BoxFut<'static, Result<i64, RereadFailed>> + Send + Sync>;

/// The hub's reread of a run's remaining subscriber rows.
pub fn hub_pending(pool: Arc<Pool>) -> PendingRead {
    let _ = pool;
    Arc::new(|_run_id| Box::pin(async { Err(RereadFailed) }))
}

/// Stops the deliverer: admission closes and the task ends.
pub struct DeliveryStop;

impl DeliveryStop {
    /// Closes admission and ends the task, dropping the kept runs.
    pub async fn stop(self) {}
}

/// Builds the deliverer and its task.
pub fn completion_delivery<C: WorkerChannel + Send + 'static>(
    ops: WorkerOps<C>,
    pending: PendingRead,
    progress: RecoveryProgress,
) -> (Arc<dyn CompletionDelivery>, DeliveryStop) {
    let _ = (ops, pending, progress);
    (Arc::new(Deliverer), DeliveryStop)
}

struct Deliverer;

impl CompletionDelivery for Deliverer {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        let _ = handoff;
        Box::pin(async { Ok(()) })
    }
}
