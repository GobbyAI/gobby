//! The daemon's deliverer of terminal run completions (docs/port/record.md, the completion
//! hand-off default).
//!
//! It keeps each handed-off run in memory and delivers it from one task. The default worker
//! owner calls its op and rereads the subscriber rows. The agents cut selects the fenced
//! native delivery port. Serve stops the deliverer after the runtime owner ends.
//!
//! A second task revokes the managed credentials of each handed-off run, once, as Python does
//! after an ending commits (`_execute_terminal_transition` in
//! `src/gobby/storage/agents/_lifecycle.py`). It waits neither for the delivery nor for the
//! recovery gate, and a failure is only logged.
//!
//! Conditions for the endings that do not hand off yet, and for serve:
//! - Nothing may bind an ending until its caller hands each run it ended to this deliverer
//!   after the commit. The header of each such ending names the condition.
//! - Without this deliverer nothing is revoked. A form of serve that ends runs natively and
//!   does not build it needs a revoke of its own first.
//! - A handoff refused at shutdown, a revoke cut off by a stop or a crash, and a hub failure
//!   are left to `reconcile_daemon`, which Python runs at each daemon start in the worker op
//!   `recovery.agent_run_reconciliation`. Whoever ports that op keeps the call.
//!
//! That later call has three gaps, all in Python today: it is skipped when the worker has no
//! agent runner, it does not run again before the next start, and it is skipped when the
//! credential rotation before it raises. Until then the login ends at its own expiry.
//!
//! A revoke that did not complete because sessions were still open has already stopped new
//! logins. A connection that survived it stays usable until it closes or a later revoke ends
//! it.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::{StreamExt, stream::FuturesUnordered};
use gobby_agents::runs::RunStatus;
use gobby_agents::runs::completion::{
    CompletionDelivery, CompletionHandoff, CompletionRefusal, ComposedResult,
};
use gobby_core::family::Extensions;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::recovery_step::{RecoveryProgress, RecoverySlot};
use gobby_core::route_family::BoxFut;
use gobby_runtime::managed::ManagedCredentials;
use gobby_runtime::managed_credentials_for_home;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};
use uuid::Uuid;

use crate::lifecycle::worker_exchange::{ExchangeError, ReplyFuture};
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::{OpError, WorkerOps};

pub(crate) mod native;

#[cfg(test)]
#[path = "completion_delivery_tests.rs"]
mod tests;

#[cfg(test)]
pub(crate) use tests::attempt_for_worker_test;

/// The worker op that rereads a terminal run and delivers it.
pub const EXISTING_OP: &str = "agents.deliver_existing_terminal_run";
/// The worker op that delivers a composed result.
pub const COMPOSED_OP: &str = "agents.deliver_composed_terminal_run";
/// How long a kept run waits before its next call.
pub const RETRY: Duration = Duration::from_secs(5);
/// How long delivery waits for the worker before its first subscriber reread.
pub const OP_DEADLINE: Duration = Duration::from_secs(30);

/// The subscriber reread failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RereadFailed;

/// Counts a run's remaining `completion_subscribers` rows.
pub type PendingRead =
    Arc<dyn Fn(Uuid) -> BoxFut<'static, Result<i64, RereadFailed>> + Send + Sync>;

pub(crate) const COUNT_PENDING_SUBSCRIBERS: &str =
    "SELECT count(*) FROM completion_subscribers WHERE completion_id = $1";

/// The hub's reread of a run's remaining subscriber rows.
pub fn hub_pending(pool: Arc<Pool>) -> PendingRead {
    Arc::new(move |run_id| {
        let pool = Arc::clone(&pool);
        Box::pin(async move {
            let client = pool.get().await.map_err(|_| RereadFailed)?;
            let row = client
                .query_one(COUNT_PENDING_SUBSCRIBERS, &[&run_id])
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

/// The warning logged for the failure, without the run id.
impl fmt::Display for RevokeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "credential revoke is unavailable on this daemon",
            Self::StatusUnread => "credential revoke skipped a run whose status could not be read",
            Self::NotEnded => "credential revoke skipped a run that is missing or has not ended",
            Self::Incomplete(code) => {
                return write!(f, "credential revoke did not complete: {code}");
            }
            Self::Failed => "credential revoke failed",
        })
    }
}

/// Revokes the managed credentials of a run that has ended.
pub type RevokeRun = Arc<dyn Fn(Uuid) -> BoxFut<'static, Result<(), RevokeFailure>> + Send + Sync>;

/// What the deliverer asks of the hub itself.
pub struct HubPorts {
    /// The pool whose lease each delivery attempt runs under.
    pub pool: Arc<Pool>,
    pub pending: PendingRead,
    pub revoke: RevokeRun,
    pub(crate) pool: Option<Arc<Pool>>,
}

/// Both ports over the serve pool. When the revoke cannot be built it refuses every run, and
/// delivery still starts.
pub fn hub_ports(pool: &Arc<Pool>, home: &Path, database_url: Option<&str>) -> HubPorts {
    HubPorts {
        pool: Arc::clone(pool),
        pending: hub_pending(Arc::clone(pool)),
        pool: Some(Arc::clone(pool)),
        revoke: hub_revoke(pool, home, database_url)
            .unwrap_or_else(|| Arc::new(|_| Box::pin(async { Err(RevokeFailure::Unavailable) }))),
    }
}

/// The revoke over the serve pool, or `None` without a database address or a UUID machine id.
fn hub_revoke(pool: &Arc<Pool>, home: &Path, database_url: Option<&str>) -> Option<RevokeRun> {
    let machine = read_machine_id_from_home(home).ok()?.parse().ok()?;
    let credentials = Arc::new(managed_credentials_for_home(
        Arc::clone(pool),
        database_url?.to_owned(),
        machine,
        home,
    ));
    let pool = Arc::clone(pool);
    Some(Arc::new(move |run_id| {
        let (pool, credentials) = (Arc::clone(&pool), Arc::clone(&credentials));
        Box::pin(async move { revoke_ended(&pool, &credentials, run_id).await })
    }))
}

/// Reads the run's status once and, when the run has ended, revokes every login it holds.
async fn revoke_ended(
    pool: &Pool,
    credentials: &ManagedCredentials,
    run_id: Uuid,
) -> Result<(), RevokeFailure> {
    let status = stored_status(pool, run_id)
        .await?
        .as_deref()
        .and_then(RunStatus::parse)
        .filter(|status| {
            matches!(
                status,
                RunStatus::Success | RunStatus::Error | RunStatus::Timeout | RunStatus::Cancelled
            )
        })
        .ok_or(RevokeFailure::NotEnded)?;
    let reason = format!("agent-run-{}", status.as_str());
    let outcome = credentials
        .revoke(run_id, None, &reason)
        .await
        .map_err(|_| RevokeFailure::Failed)?;
    if outcome.completed {
        Ok(())
    } else {
        Err(RevokeFailure::Incomplete(
            outcome.failure_code.unwrap_or_default(),
        ))
    }
}

/// The run's stored status, or `None` without the run. The pool connection is given back
/// before the revoke takes its own.
async fn stored_status(pool: &Pool, run_id: Uuid) -> Result<Option<String>, RevokeFailure> {
    let unread = |_| RevokeFailure::StatusUnread;
    let client = pool.get().await.map_err(|_| RevokeFailure::StatusUnread)?;
    client
        .query_opt("SELECT status FROM agent_runs WHERE id = $1", &[&run_id])
        .await
        .map_err(unread)?
        .map(|row| row.try_get(0))
        .transpose()
        .map_err(unread)
}

/// Where an accepted handoff goes: the run to its delivery, its id to the revoke.
struct Queues {
    handoffs: mpsc::UnboundedSender<AdmittedHandoff>,
    revokes: mpsc::UnboundedSender<Uuid>,
    native: native::NativePort,
}

type Admission = Arc<Mutex<Option<Queues>>>;

/// Stops the deliverer: admission closes and both tasks end.
pub struct DeliveryStop {
    admission: Admission,
    native: native::NativePort,
    halt: watch::Sender<bool>,
    task: JoinHandle<()>,
    revoking: JoinHandle<()>,
}

impl DeliveryStop {
    /// Closes admission and ends both tasks, dropping the kept runs and a revoke in progress.
    pub async fn stop(self) {
        self.admission
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        self.halt.send_replace(true);
        let _ = self.task.await;
        let _ = self.revoking.await;
    }
}

/// Builds the deliverer and its two tasks.
pub fn completion_delivery<C: WorkerChannel + Send + 'static>(
    ops: WorkerOps<C>,
    ports: HubPorts,
    progress: RecoveryProgress,
) -> (Arc<dyn CompletionDelivery>, DeliveryStop) {
    let (handoffs, received) = mpsc::unbounded_channel();
    let (revokes, ended) = mpsc::unbounded_channel();
    let (native, scheduled) = native::NativePort::new();
    let admission: Admission = Arc::new(Mutex::new(Some(Queues {
        handoffs,
        revokes,
        native: native.clone(),
    })));
    let (halt, halted) = watch::channel(false);
    let revoking = tokio::spawn(revoke_each(ports.revoke, ended, halted.clone()));
    let delivery_port = native.clone();
    let task = tokio::spawn(async move {
        tokio::select! {
            () = deliver(ops, ports.pool, ports.pending, progress, received, halted.clone(), delivery_port) => {}
            () = native::retry(scheduled, halted) => {}
        }
    });
    let stop = DeliveryStop {
        admission: Arc::clone(&admission),
        native,
        halt,
        task,
        revoking,
    };
    (
        Arc::new(Deliverer {
            admission,
            pool: ports.pool,
        }),
        stop,
    )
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
    extensions.insert(stop.native.clone());
    stop
}

struct Deliverer {
    admission: Admission,
    pool: Option<Arc<Pool>>,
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
            Some(queues) if !queues.native.unavailable() => {
                let run_id = run_of(&handoff);
                let native_fence = queues.native.live().map(native::NativeDelivery::capture);
                let capture = self.pool.as_ref().map(|pool| pool.effective_capture());
                let accepted = queues
                    .handoffs
                    .send(AdmittedHandoff {
                        handoff,
                        capture,
                        native_fence,
                    })
                    .is_ok();
                if accepted && queues.revokes.send(run_id).is_err() {
                    warn_unrevoked(run_id, &RevokeFailure::Unavailable);
                }
                accepted
            }
            _ => false,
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

fn warn_unrevoked(run_id: Uuid, failure: &RevokeFailure) {
    tracing::warn!(target: "gobby.agents", run_id = %run_id, "{failure}");
}

/// The revoke task: one attempt for each accepted hand-off, one run at a time.
async fn revoke_each(
    revoke: RevokeRun,
    mut ended: mpsc::UnboundedReceiver<Uuid>,
    mut halt: watch::Receiver<bool>,
) {
    let each = async {
        while let Some(run_id) = ended.recv().await {
            if let Err(failure) = revoke(run_id).await {
                warn_unrevoked(run_id, &failure);
            }
        }
    };
    tokio::select! {
        biased;
        () = halted(&mut halt) => {}
        () = each => {}
    }
}

struct AdmittedHandoff {
    handoff: CompletionHandoff,
    capture: Option<FenceCapture>,
    native_fence: Option<FenceCapture>,
}

/// A kept run is due again only after its latest call or late reply has been reconciled.
struct Kept {
    delivery: AdmittedHandoff,
    due: Option<Instant>,
    admitted: u64,
    retry_generation: Option<u64>,
    late_cancel: Option<oneshot::Sender<()>>,
}

struct LateCompletion {
    run_id: Uuid,
    admitted: u64,
    retry_on: Option<u64>,
    count: Result<i64, RereadFailed>,
}

/// Keeps a hand-off, replacing any earlier one for its run; it is due at once.
fn keep(kept: &mut HashMap<Uuid, Kept>, admitted: &mut u64, delivery: AdmittedHandoff) {
    *admitted += 1;
    let entry = Kept {
        due: Some(Instant::now()),
        admitted: *admitted,
        delivery,
        retry_generation: None,
        late_cancel: None,
    };
    kept.insert(run_of(&entry.delivery.handoff), entry);
}

/// The one task. A later hand-off for a kept run replaces it, also while recovery is pending
/// or a call is in flight: the hand-offs admitted so far are taken in after the recovery gate
/// and before each call, and a call whose hand-off was replaced meanwhile settles nothing.
async fn deliver<C: WorkerChannel + Send + 'static>(
    ops: WorkerOps<C>,
    pool: Arc<Pool>,
    pending: PendingRead,
    progress: RecoveryProgress,
    mut received: mpsc::UnboundedReceiver<AdmittedHandoff>,
    mut halt: watch::Receiver<bool>,
    native: native::NativePort,
) {
    let mut kept: HashMap<Uuid, Kept> = HashMap::new();
    let mut admitted = 0_u64;
    let mut late = FuturesUnordered::new();
    loop {
        let next = kept.values().filter_map(|entry| entry.due).min();
        tokio::select! {
            biased;
            () = halted(&mut halt) => return,
            handoff = received.recv() => {
                let Some(handoff) = handoff else { return };
                keep(&mut kept, &mut admitted, handoff);
                continue;
            }
            Some(report) = late.next(), if !late.is_empty() => {
                let Some(LateCompletion { run_id, admitted, retry_on, count }) = report else {
                    continue;
                };
                let Some(entry) = kept.get_mut(&run_id).filter(|entry| entry.admitted == admitted) else {
                    continue;
                };
                drop(entry.late_cancel.take());
                if entry.retry_generation.is_some() {
                    log_pending(run_id, count);
                    kept.remove(&run_id);
                } else if let Some(generation) = retry_on {
                    entry.retry_generation = Some(generation);
                    entry.due = Some(Instant::now());
                } else {
                    kept.remove(&run_id);
                }
                continue;
            }
            () = sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {}
        }
        tokio::select! {
            biased;
            () = halted(&mut halt) => return,
            _ = progress.wait_reached(RecoverySlot::CompletionSubscriberRecovery) => {}
        }
        while let Ok(handoff) = received.try_recv() {
            keep(&mut kept, &mut admitted, handoff);
        }
        let now = Instant::now();
        let Some((&run_id, entry)) = kept
            .iter()
            .find(|(_, entry)| entry.due.is_some_and(|due| due <= now))
        else {
            continue;
        };
        let called = entry.admitted;
        let retry_generation = entry.retry_generation;
        let outcome = tokio::select! {
            biased;
            () = halted(&mut halt) => return,
            outcome = deliver_one(&ops, &pending, &native, &entry.delivery, retry_generation) => outcome,
        };
        while let Ok(handoff) = received.try_recv() {
            keep(&mut kept, &mut admitted, handoff);
        }
        let Some(entry) = kept
            .get_mut(&run_id)
            .filter(|entry| entry.admitted == called)
        else {
            continue;
        };
        match outcome {
            Attempt::Settled | Attempt::Dropped => {
                kept.remove(&run_id);
            }
            Attempt::Exhausted(count) => {
                log_pending(run_id, count);
                kept.remove(&run_id);
            }
            Attempt::Retry => entry.due = Some(Instant::now() + RETRY),
            Attempt::Late { generation, reply } => {
                entry.due = None;
                let pending = Arc::clone(&pending);
                let capture = entry.delivery.capture.clone();
                let worker = ops.clone();
                let (cancel, cancelled) = oneshot::channel();
                entry.late_cancel = Some(cancel);
                late.push(async move {
                    tokio::select! {
                        biased;
                        _ = cancelled => None,
                        result = async {
                            let replied = matches!(
                                reply.await,
                                Ok(_) | Err(ExchangeError::OpFailed(_) | ExchangeError::Refused(_))
                            );
                            let count = reread_late(
                                &pending, run_id, replied && retry_generation.is_none(),
                                || worker.serves_generation(generation)
                                    && capture.as_ref().is_none_or(FenceCapture::is_current),
                            ).await;
                            LateCompletion {
                                run_id,
                                admitted: called,
                                retry_on: (replied && matches!(count, Ok(1..))).then_some(generation),
                                count,
                            }
                        } => Some(result),
                    }
                });
            }
        }
    }
}

async fn deliver_one<C: WorkerChannel + Send + 'static>(
    ops: &WorkerOps<C>,
    pool: &Pool,
    pending: &PendingRead,
    native: &native::NativePort,
    admitted: &AdmittedHandoff,
    retry_generation: Option<u64>,
) -> Attempt {
    if let (Some(delivery), Some(fence)) = (native.live(), &admitted.native_fence) {
        return match fence
            .clone()
            .scope(delivery.deliver(&admitted.handoff))
            .await
        {
            Ok(native::DeliveryResult::Settled) => Attempt::Settled,
            Ok(native::DeliveryResult::RetryWake) => Attempt::Retry,
            Err(error) if native::lost_authority(&error) => Attempt::Dropped,
            Err(error) => {
                tracing::warn!(
                    target: "gobby.agents",
                    run_id = %run_of(&admitted.handoff),
                    error_class = native::error_class(&error),
                    "Native agent completion delivery will retry"
                );
                Attempt::Retry
            }
        };
    }
    if admitted
        .capture
        .as_ref()
        .is_some_and(|capture| !capture.is_current())
    {
        return Attempt::Dropped;
    }
    let worker = admitted.capture.as_ref().map_or_else(
        || ops.clone(),
        |capture| ops.with_capture(Some(capture.clone())),
    );
    attempt(&worker, pending, &admitted.handoff, retry_generation).await
}

fn run_of(handoff: &CompletionHandoff) -> Uuid {
    match handoff {
        CompletionHandoff::Existing { run_id, .. } | CompletionHandoff::Composed { run_id, .. } => {
            *run_id
        }
    }
}

/// What the delivery task can conclude after one call and its first reread.
enum Attempt {
    Settled,
    Dropped,
    Exhausted(Result<i64, RereadFailed>),
    Retry,
    Late { generation: u64, reply: ReplyFuture },
}

fn log_pending(run_id: Uuid, count: Result<i64, RereadFailed>) {
    match count {
        Ok(count @ 1..) => {
            tracing::error!(target: "gobby.agents", completion_id = %run_id, pending_subscribers = count,
                "completion delivery retry left subscribers pending");
        }
        Err(RereadFailed) => {
            tracing::error!(target: "gobby.agents", completion_id = %run_id,
                "completion delivery retry subscribers could not be counted");
        }
        Ok(_) => {}
    }
}

async fn reread_late(
    pending: &PendingRead,
    run_id: Uuid,
    retry_read: bool,
    still_serves: impl Fn() -> bool,
) -> Result<i64, RereadFailed> {
    let mut count = pending(run_id).await;
    while retry_read && count.is_err() && still_serves() {
        tokio::time::sleep(RETRY).await;
        if !still_serves() {
            break;
        }
        count = pending(run_id).await;
    }
    count
}

async fn attempt<C: WorkerChannel + Send + 'static>(
    ops: &WorkerOps<C>,
    pool: &Pool,
    pending: &PendingRead,
    handoff: &CompletionHandoff,
    retry_generation: Option<u64>,
) -> Attempt {
    let Some(client) = ops.current() else {
        return if retry_generation.is_some() {
            Attempt::Dropped
        } else {
            Attempt::Retry
        };
    };
    let generation = client.generation();
    if retry_generation
        .is_some_and(|original| original != generation || client.stop_flag().is_set())
    {
        return Attempt::Dropped;
    }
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
    let (result, observed) = client
        .invoke_completion(op, params, Instant::now() + OP_DEADLINE)
        .await;
    if observed.refused {
        return Attempt::Dropped;
    }
    if let Some(reply) = observed.late_reply {
        // The second read, after the exchange finishes, decides whether another write helps.
        let _ = pending(run_id).await;
        return Attempt::Late { generation, reply };
    }
    if retry_generation.is_some() {
        if result == Err(OpError::Unwritten) {
            return Attempt::Retry;
        }
        if observed.dispatched {
            return Attempt::Exhausted(pending(run_id).await);
        }
        return Attempt::Dropped;
    }
    match result {
        Ok(Value::Bool(false)) if op == EXISTING_OP => {
            tracing::warn!(
                target: "gobby.agents",
                run_id = %run_id,
                "completion delivery dropped a run the worker found missing or not terminal"
            );
            return Attempt::Settled;
        }
        // A reply, or a reply that may have been lost: the reread settles it.
        Ok(_) | Err(OpError::Channel) => {}
        Err(_) => return Attempt::Retry,
    }
    match pending(run_id).await {
        Ok(0) => Attempt::Settled,
        _ if observed.dispatched && result == Err(OpError::Channel) => Attempt::Dropped,
        _ => Attempt::Retry,
    }
}
