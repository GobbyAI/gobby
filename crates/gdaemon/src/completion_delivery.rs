//! The daemon's deliverer of terminal run completions (docs/port/record.md, the completion
//! hand-off default).
//!
//! It keeps each handed-off run in memory and, from one task, calls the worker op that
//! delivers it, then rereads the run's `completion_subscribers` rows. Serve builds it for a
//! worker the Rust runner serves and stops it after the runtime owner ends.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use gobby_agents::runs::completion::{
    CompletionDelivery, CompletionHandoff, CompletionRefusal, ComposedResult,
};
use gobby_core::family::Extensions;
use gobby_core::postgres_pool::Pool;
use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};
use uuid::Uuid;

use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{OpError, WorkerOps};

#[cfg(test)]
#[path = "completion_delivery_tests.rs"]
mod tests;

/// The worker op that rereads a terminal run and delivers it.
pub const EXISTING_OP: &str = "agents.deliver_existing_terminal_run";
/// The worker op that delivers a composed result.
pub const COMPOSED_OP: &str = "agents.deliver_composed_terminal_run";
/// How long a kept run waits before its next call.
pub const RETRY: Duration = Duration::from_secs(5);
/// How long one delivery call may take. A call whose frame was written and whose deadline
/// passes retires the worker generation, so the bound is generous.
pub const OP_DEADLINE: Duration = Duration::from_secs(30);

/// The subscriber reread failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RereadFailed;

/// Counts a run's remaining `completion_subscribers` rows.
pub type PendingRead =
    Arc<dyn Fn(Uuid) -> BoxFut<'static, Result<i64, RereadFailed>> + Send + Sync>;

/// The hub's reread of a run's remaining subscriber rows.
pub fn hub_pending(pool: Arc<Pool>) -> PendingRead {
    Arc::new(move |run_id| {
        let pool = Arc::clone(&pool);
        Box::pin(async move {
            let client = pool.get().await.map_err(|_| RereadFailed)?;
            let row = client
                .query_one(
                    "SELECT count(*) FROM completion_subscribers WHERE completion_id = $1",
                    &[&run_id],
                )
                .await
                .map_err(|_| RereadFailed)?;
            row.try_get(0).map_err(|_| RereadFailed)
        })
    })
}

/// Why a run's managed credentials were not revoked. No value carries an error's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevokeFailure {
    /// This daemon's home or bootstrap does not name what a revoke needs.
    Unavailable,
    /// The run's status could not be read.
    StatusUnread,
    /// The run is missing or has not ended.
    NotEnded,
    /// The revoke did not complete. Its retry record holds this code.
    Incomplete(String),
    /// The revoke returned an error.
    Failed,
}

/// Revokes the managed credentials of a run that has ended.
pub type RevokeRun = Arc<dyn Fn(Uuid) -> BoxFut<'static, Result<(), RevokeFailure>> + Send + Sync>;

/// What the deliverer asks of the hub itself.
pub struct HubPorts {
    pub pending: PendingRead,
    pub revoke: RevokeRun,
}

/// Both ports over the serve pool. When the revoke cannot be built it refuses every run, and
/// delivery still starts.
pub fn hub_ports(pool: &Arc<Pool>, _home: &Path, _database_url: Option<&str>) -> HubPorts {
    HubPorts {
        pending: hub_pending(Arc::clone(pool)),
        revoke: Arc::new(|_| Box::pin(async { Err(RevokeFailure::Unavailable) })),
    }
}

type Admission = Arc<Mutex<Option<mpsc::UnboundedSender<CompletionHandoff>>>>;

/// Stops the deliverer: admission closes and the task ends.
pub struct DeliveryStop {
    admission: Admission,
    halt: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl DeliveryStop {
    /// Closes admission and ends the task, dropping the kept runs.
    pub async fn stop(self) {
        self.admission
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self.halt.send_replace(true);
        let _ = self.task.await;
    }
}

/// Builds the deliverer and its task.
pub fn completion_delivery<C: WorkerChannel + Send + 'static>(
    ops: WorkerOps<C>,
    ports: HubPorts,
    progress: RecoveryProgress,
) -> (Arc<dyn CompletionDelivery>, DeliveryStop) {
    let (handoffs, received) = mpsc::unbounded_channel();
    let admission: Admission = Arc::new(Mutex::new(Some(handoffs)));
    let (halt, halted) = watch::channel(false);
    let task = tokio::spawn(deliver(ops, ports.pending, progress, received, halted));
    let stop = DeliveryStop {
        admission: Arc::clone(&admission),
        halt,
        task,
    };
    (Arc::new(Deliverer { admission }), stop)
}

/// Builds the deliverer for serve, puts its handle in the families' extensions as
/// `Arc<dyn CompletionDelivery>`, and returns its stop.
pub fn serve_completion<C: WorkerChannel + Send + 'static>(
    extensions: &mut Extensions,
    ops: WorkerOps<C>,
    ports: HubPorts,
    progress: RecoveryProgress,
) -> DeliveryStop {
    let (delivery, stop) = completion_delivery(ops, ports, progress);
    extensions.insert(delivery);
    stop
}

struct Deliverer {
    admission: Admission,
}

impl CompletionDelivery for Deliverer {
    fn deliver_completion(
        &self,
        handoff: CompletionHandoff,
    ) -> BoxFut<'_, Result<(), CompletionRefusal>> {
        let admitted = match &*self
            .admission
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            Some(handoffs) => handoffs.send(handoff).is_ok(),
            None => false,
        };
        Box::pin(async move {
            if admitted {
                Ok(())
            } else {
                Err(CompletionRefusal::AdmissionClosed)
            }
        })
    }
}

/// Returns once a stop is asked for, or once its sender is gone.
async fn halted(halt: &mut watch::Receiver<bool>) {
    let _ = halt.wait_for(|halted| *halted).await;
}

/// A kept run: its latest hand-off, the time of its next call, and the admission number of
/// that hand-off.
struct Kept {
    handoff: CompletionHandoff,
    due: Instant,
    admitted: u64,
}

/// Keeps a hand-off, replacing any earlier one for its run; it is due at once.
fn keep(kept: &mut HashMap<Uuid, Kept>, admitted: &mut u64, handoff: CompletionHandoff) {
    *admitted += 1;
    let entry = Kept {
        due: Instant::now(),
        admitted: *admitted,
        handoff,
    };
    kept.insert(run_of(&entry.handoff), entry);
}

/// The one task. A later hand-off for a kept run replaces it, also while recovery is pending
/// or a call is in flight: the hand-offs admitted so far are taken in after the recovery gate
/// and before each call, and a call whose hand-off was replaced meanwhile settles nothing.
async fn deliver<C: WorkerChannel + Send + 'static>(
    ops: WorkerOps<C>,
    pending: PendingRead,
    progress: RecoveryProgress,
    mut received: mpsc::UnboundedReceiver<CompletionHandoff>,
    mut halt: watch::Receiver<bool>,
) {
    let mut kept: HashMap<Uuid, Kept> = HashMap::new();
    let mut admitted = 0_u64;
    loop {
        let next = kept.values().map(|entry| entry.due).min();
        tokio::select! {
            biased;
            () = halted(&mut halt) => return,
            handoff = received.recv() => {
                let Some(handoff) = handoff else { return };
                keep(&mut kept, &mut admitted, handoff);
                continue;
            }
            () = sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {}
        }
        // One call per pass, each behind the recovery gate, until no kept run is due.
        loop {
            tokio::select! {
                biased;
                () = halted(&mut halt) => return,
                _ = progress.wait_reached(RecoverySlot::CompletionSubscriberRecovery) => {}
            }
            while let Ok(handoff) = received.try_recv() {
                keep(&mut kept, &mut admitted, handoff);
            }
            let now = Instant::now();
            let Some((&run_id, entry)) = kept.iter().find(|(_, entry)| entry.due <= now) else {
                break;
            };
            let called = entry.admitted;
            let settled = tokio::select! {
                biased;
                () = halted(&mut halt) => return,
                settled = attempt(&ops, &pending, &entry.handoff) => settled,
            };
            while let Ok(handoff) = received.try_recv() {
                keep(&mut kept, &mut admitted, handoff);
            }
            if kept
                .get(&run_id)
                .is_some_and(|entry| entry.admitted == called)
            {
                if settled {
                    kept.remove(&run_id);
                } else if let Some(entry) = kept.get_mut(&run_id) {
                    entry.due = Instant::now() + RETRY;
                }
            }
        }
    }
}

fn run_of(handoff: &CompletionHandoff) -> Uuid {
    match handoff {
        CompletionHandoff::Existing { run_id, .. } | CompletionHandoff::Composed { run_id, .. } => {
            *run_id
        }
    }
}

/// One call and its reread; true when the run leaves the set.
async fn attempt<C: WorkerChannel + Send + 'static>(
    ops: &WorkerOps<C>,
    pending: &PendingRead,
    handoff: &CompletionHandoff,
) -> bool {
    let (run_id, op, params) = match handoff {
        CompletionHandoff::Existing { run_id, message } => (
            *run_id,
            EXISTING_OP,
            json!({"run_id": run_id.to_string(), "message": message}),
        ),
        CompletionHandoff::Composed {
            run_id,
            result,
            message,
        } => (
            *run_id,
            COMPOSED_OP,
            json!({
                "run_id": run_id.to_string(),
                "result": result.as_ref().map(ComposedResult::to_value),
                "message": message,
            }),
        ),
    };
    match ops.invoke(op, params, Instant::now() + OP_DEADLINE).await {
        Ok(Value::Bool(false)) if op == EXISTING_OP => {
            tracing::warn!(
                target: "gobby.agents",
                run_id = %run_id,
                "completion delivery dropped a run the worker found missing or not terminal"
            );
            return true;
        }
        // A reply, or a reply that may have been lost: the reread settles it.
        Ok(_) | Err(OpError::Deadline | OpError::Channel) => {}
        Err(_) => return false,
    }
    matches!(pending(run_id).await, Ok(0))
}
