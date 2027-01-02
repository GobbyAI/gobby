//! The lifecycle op client: R6's typed calls to the worker over R4's exchange.
//!
//! Each call is one lent sequence on the generation's [`ExchangeClient`], so R4's driver stays
//! the one owner of the link. A call checks its generation's [`StopFlag`] before it is queued and
//! again at dispatch, with no await between that check and the frame's write, so no call
//! dispatched after a stop began writes a frame. A call already dispatched when the stop begins
//! is the stop's in-flight call; the stop drains it. A call's own deadline never cancels a write
//! in progress: a call that began and missed its deadline asks the supervisor to replace the
//! worker. The exchange alone bounds unadmitted calls, read-only calls, notice wakes,
//! composer ops and the bounded writers and polls. A call that carries its caller's lease
//! ([`WorkerOps::under_lease`]) is refused at the same two points once that lease was lost.
//! A bounded writer also refuses a lease that is no longer current.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use gobby_core::postgres_pool::{FenceCapture, Pool};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout_at};

use super::worker_channel::WorkerLink;
pub use super::worker_exchange::StopFlag;
use super::worker_exchange::{
    ExchangeClient, ExchangeError, Lend, LendFuture, ReplyFuture, Request, Retire, lend, log_retire,
};
use super::worker_handshake::{ErrorBody, WorkerCallError, WorkerChannel, perform_recovery_invoke};

/// Why a lifecycle op produced no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpError {
    /// No worker is attached, or the worker is not ready.
    NotServing,
    /// The worker does not serve the op.
    UnknownCommand,
    /// The op ran and raised, with the worker's message.
    OpFailed(String),
    /// The call's frame was written and its caller's deadline passed first.
    Deadline,
    /// No frame was written: the queue was full, or the deadline or the caller went first.
    /// Nothing reached the worker, so the call may be made again.
    Unwritten,
    /// The exchange cannot take the call: a stop has begun, or it is closed or lost.
    Channel,
    /// The op is outside the fixed set for the requested class. Nothing was written.
    Inadmissible,
}

/// The ops [`WorkerOpClient::invoke_unadmitted`] may send: only managed admission, the op that
/// proves its caller's credential.
pub const UNADMITTED_OPS: &[&str] = &["admit_managed_activation"];

/// The least time a call must have left at dispatch for its frame to be written. A call with
/// less writes nothing and answers [`OpError::Unwritten`], so it is never written only to miss
/// its deadline and retire the worker.
pub const MIN_WRITE_BUDGET: Duration = Duration::from_millis(100);

/// The class of a call the worker's full queue refused. Nothing was sent, and other refusals that
/// answer [`OpError::Unwritten`] have their own class.
pub(crate) const QUEUE_FULL: &str = "queue_full";

/// How long a call that waits for a place pauses before it asks the full queue again.
const PLACE_WAIT: Duration = Duration::from_millis(50);

pub(crate) enum NoticeWakeOp {
    Submit,
    Poll,
}

/// The ops [`WorkerOpClient::invoke_composer`] may send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ComposerOp {
    RecordSubmit,
    RecordQueuedSubmit,
    OpenWait,
    CloseWait,
    Block,
}

pub(crate) const HANDOFF_DELIVERY_OP: &str = "handoff_delivery";

impl ComposerOp {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::RecordSubmit => "composer.record_submit",
            Self::RecordQueuedSubmit => "composer.record_queued_submit",
            Self::OpenWait => "composer.open_wait",
            Self::CloseWait => "composer.close_wait",
            Self::Block => "composer.block",
        }
    }
}

#[derive(Default)]
pub(crate) struct CompletionObservation {
    pub(crate) late_reply: Option<ReplyFuture>,
    pub(crate) refused: bool,
    pub(crate) dispatched: bool,
}

pub(crate) type McpInventory = BTreeMap<String, serde_json::Map<String, Value>>;

/// A typed client for one exchange generation.
pub struct WorkerOpClient<C = WorkerLink> {
    client: ExchangeClient<C>,
    stop: StopFlag,
    retire: mpsc::UnboundedSender<Retire>,
    generation: u64,
    /// The caller's lease, for calls that must not begin once it was lost.
    lease: Option<FenceCapture>,
    handoffs: Arc<Mutex<Vec<Arc<HandoffRequest>>>>,
    mcp_inventory: Option<Arc<McpInventory>>,
}

impl<C> Clone for WorkerOpClient<C> {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            stop: self.stop.clone(),
            retire: self.retire.clone(),
            generation: self.generation,
            lease: self.lease.clone(),
            handoffs: Arc::clone(&self.handoffs),
            mcp_inventory: self.mcp_inventory.clone(),
        }
    }
}

impl<C: WorkerChannel + Send + 'static> WorkerOpClient<C> {
    /// Wraps `generation`'s `client` with that generation's `stop` flag and the supervisor's
    /// `retire` sender.
    pub fn new(
        client: ExchangeClient<C>,
        generation: u64,
        stop: StopFlag,
        retire: mpsc::UnboundedSender<Retire>,
    ) -> Self {
        Self {
            client,
            stop,
            retire,
            generation,
            lease: None,
            handoffs: Arc::default(),
            mcp_inventory: None,
        }
    }

    pub(super) fn with_mcp_inventory(mut self, inventory: Option<McpInventory>) -> Self {
        self.mcp_inventory = inventory.map(Arc::new);
        self
    }

    /// The exchange generation this client calls.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The frame now on this generation's link, if any.
    pub(crate) fn frame_in_flight(&self) -> Option<u64> {
        self.client.frame_in_flight()
    }

    /// This generation's stop flag.
    pub fn stop_flag(&self) -> &StopFlag {
        &self.stop
    }

    /// Invokes `op` with `params`, answering by `deadline`.
    ///
    /// A call refused before its frame was written (a stop, a full or closed exchange, a
    /// deadline missed in the queue, or a caller that went away) writes nothing and retires
    /// nothing. A call whose frame was written and that misses `deadline` sends one [`Retire`]
    /// for this generation.
    pub async fn invoke(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        self.call(op, params, deadline, Admission::Admitted).await
    }

    /// Submits or polls a notice wake, waiting for a place in a full queue until `deadline`.
    pub(crate) async fn invoke_notice_wake(
        &self,
        op: NoticeWakeOp,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        let op = match op {
            NoticeWakeOp::Submit => "submit_notice_wakes",
            NoticeWakeOp::Poll => "poll_live_wakes",
        };
        self.call_with_place(op, params, deadline, Admission::NoticeWake)
            .await
            .map_err(|(error, _)| error)
    }

    /// Invokes a composer op, answering by `deadline`. A call whose frame was written and that
    /// misses `deadline` answers [`OpError::Deadline`] and retires nothing: the late op still
    /// reaches the ledger. The exchange holds the frame to
    /// [`UNADMITTED_BOUND`](super::worker_exchange::UNADMITTED_BOUND) and retires the generation
    /// if it is still unanswered then. A refusal names its fixed class.
    pub(crate) async fn invoke_composer(
        &self,
        op: ComposerOp,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, (OpError, &'static str)> {
        self.call_observing(op.name(), params, deadline, Admission::Composer, None)
            .await
    }

    /// Delivers a handoff using the composer exchange bound, waiting for a place in a full queue
    /// until `deadline`. Identical pending requests are refused without writing a second frame.
    /// A refusal names its class; [`QUEUE_FULL`] is already logged.
    pub(crate) async fn invoke_handoff_delivery(
        &self,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, (OpError, &'static str)> {
        self.call_with_place(HANDOFF_DELIVERY_OP, params, deadline, Admission::Composer)
            .await
    }

    /// Holds a dispatched write to the exchange bound and checks the caller's captured authority.
    pub(crate) async fn invoke_bounded(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        self.call(op, params, deadline, Admission::Bounded).await
    }

    /// [`Self::invoke_bounded`], waiting for a place in a full queue until `deadline`.
    pub(crate) async fn invoke_bounded_with_place(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        self.call_with_place(op, params, deadline, Admission::Bounded)
            .await
            .map_err(|(error, _)| error)
    }

    /// Only completion delivery observes the exchange after a written caller deadline.
    pub(crate) async fn invoke_completion(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> (Result<Value, OpError>, CompletionObservation) {
        let mut observed = CompletionObservation::default();
        let result = self
            .call_observing(
                op,
                params,
                deadline,
                Admission::Bounded,
                Some(&mut observed),
            )
            .await
            .map_err(|(error, _)| error);
        (result, observed)
    }

    /// Holds a poll of worker-local results to the exchange bound, waiting for a place in a full
    /// queue until `deadline`.
    pub(crate) async fn poll_bounded(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        self.call_with_place(op, params, deadline, Admission::BoundedPoll)
            .await
            .map_err(|(error, _)| error)
    }

    /// [`Self::invoke`], waiting for a place in a full queue until `deadline`, with the fixed
    /// class name of the check that refused the call: for a caller whose own answer hides the
    /// reason and who logs it instead. [`QUEUE_FULL`] is already logged.
    pub(crate) async fn invoke_classed(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, (OpError, &'static str)> {
        self.call_with_place(op, params, deadline, Admission::Admitted)
            .await
    }

    /// Invokes `op` for a caller whose credential is not yet proven, answering by `deadline`.
    ///
    /// An op outside [`UNADMITTED_OPS`] is refused [`OpError::Inadmissible`] with no frame.
    /// Other refusals before the write are as [`Self::invoke`]'s. A call whose frame was written and
    /// that misses `deadline` answers [`OpError::Deadline`] and retires nothing, so a caller
    /// with no proven credential cannot replace the worker by giving up. The exchange holds the
    /// frame to [`UNADMITTED_BOUND`](super::worker_exchange::UNADMITTED_BOUND) and retires the
    /// generation if it is still unanswered then.
    pub async fn invoke_unadmitted(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        if !UNADMITTED_OPS.contains(&op) {
            return Err(OpError::Inadmissible);
        }
        self.call(op, params, deadline, Admission::Unadmitted).await
    }

    /// Invoke an op from the exchange's fixed read-only table on the admitted worker.
    /// After a written call's deadline, the exchange holds the link for the reply or its bound.
    pub async fn invoke_read_only(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        self.call(op, params, deadline, Admission::ReadOnly).await
    }

    async fn call(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
        admission: Admission,
    ) -> Result<Value, OpError> {
        self.call_observing(op, params, deadline, admission, None)
            .await
            .map_err(|(error, _)| error)
    }

    /// Calls `op`, asking a full queue for a place again until `deadline`.
    ///
    /// Only [`QUEUE_FULL`] is tried again: nothing was sent then. Every try runs on this
    /// generation and under this caller's lease and repeats their checks, so a stop, a lost lease
    /// or a replaced worker ends the wait. A caller that goes away drops it.
    async fn call_with_place(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
        admission: Admission,
    ) -> Result<Value, (OpError, &'static str)> {
        self.call_with_place_until(op, params, deadline, deadline, admission, &mut |_| {})
            .await
    }

    /// [`Self::call_with_place`], asking for a place only until `place_until`. A call that has
    /// its place keeps `deadline` for the answer. `waited` learns how long the place took,
    /// before the try that follows the wait.
    async fn call_with_place_until(
        &self,
        op: &str,
        params: Value,
        place_until: Instant,
        deadline: Instant,
        admission: Admission,
        waited: &mut (dyn FnMut(Duration) + Send),
    ) -> Result<Value, (OpError, &'static str)> {
        loop {
            let answer = self
                .call_observing(op, params.clone(), deadline, admission, None)
                .await;
            if !matches!(answer, Err((_, QUEUE_FULL))) {
                return answer;
            }
            let now = Instant::now();
            if now >= place_until {
                tracing::warn!(
                    target: "gobby.daemon",
                    class = QUEUE_FULL,
                    op,
                    "worker call found no place in the queue"
                );
                return answer;
            }
            tokio::time::sleep_until(place_until.min(now + PLACE_WAIT)).await;
            waited(now.elapsed());
        }
    }

    /// [`Self::call`], with the fixed class name of the check that refused the call.
    async fn call_observing(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
        admission: Admission,
        mut observed: Option<&mut CompletionObservation>,
    ) -> Result<Value, (OpError, &'static str)> {
        if self.stop.is_set() {
            return Err((OpError::Channel, "stop_begun_at_queue"));
        }
        if let Some(code) = admission.lease_refusal(self.lease.as_ref()) {
            if let Some(observed) = observed.as_mut() {
                observed.refused = true;
            }
            let class = if code == LEASE_REPLACED {
                "lease_replaced_at_queue"
            } else {
                "lease_lost_at_queue"
            };
            return Err((OpError::NotServing, class));
        }
        let phase = Phase::default();
        let guard = AbandonOnDrop(phase.clone());
        let dispatch = Dispatch {
            phase,
            stop: self.stop.clone(),
            deadline,
            lease: self.lease.clone(),
            admission,
        };
        let request = if admission == Admission::ReadOnly {
            self.client
                .read_only_request(op, params, dispatch)
                .ok_or((OpError::Inadmissible, "inadmissible"))?
        } else {
            let handoff = if admission == Admission::Composer && op == HANDOFF_DELIVERY_OP {
                Some(
                    self.claim_handoff(&params, &dispatch.phase)
                        .ok_or((OpError::Unwritten, "handoff_in_flight"))?,
                )
            } else {
                None
            };
            let sent_op = op.to_owned();
            let sequence = lend(move |channel: &mut C, session| -> LendFuture<'_> {
                Box::pin(async move {
                    let _handoff = handoff;
                    dispatch.begin()?;
                    perform_recovery_invoke(channel, session, &sent_op, params).await
                })
            });
            if matches!(
                admission,
                Admission::Unadmitted
                    | Admission::Composer
                    | Admission::Bounded
                    | Admission::BoundedPoll
            ) {
                Request::Unadmitted(Unadmitted(sequence))
            } else {
                Request::Lend(sequence)
            }
        };
        let mut reply = self
            .client
            .try_request(request)
            .map_err(|error| match error {
                ExchangeError::Busy => (OpError::Unwritten, QUEUE_FULL),
                _ => (OpError::Channel, "exchange_not_open"),
            })?;
        let Ok(outcome) = timeout_at(deadline, &mut reply).await else {
            if guard.0.abandon() {
                return Err((OpError::Unwritten, "deadline_in_queue"));
            }
            // The frame was written and its outcome is unknown. An admitted caller's deadline
            // replaces the worker for ordinary admitted calls. Notice wakes keep admission
            // checks, and the exchange retains responsibility for transport failure and bounds.
            if admission == Admission::Admitted {
                log_retire(self.generation, Some(op), "caller deadline");
                let _ = self.retire.send(Retire {
                    generation: self.generation,
                });
            }
            if let Some(observed) = observed {
                observed.dispatched = true;
                observed.late_reply = Some(reply);
            }
            return Err((OpError::Deadline, "deadline_after_frame"));
        };
        if let Some(observed) = observed {
            observed.dispatched = !guard.0.abandon();
            observed.refused = matches!(&outcome, Err(ExchangeError::Refused(body)) if body.code == LEASE_REPLACED);
        }
        match outcome {
            Ok(delivered) => Ok(delivered.reply),
            Err(ExchangeError::OpFailed(body)) => {
                Err((OpError::OpFailed(body.message), "op_failed"))
            }
            Err(ExchangeError::Refused(body)) => Err(match body.code.as_str() {
                "unknown_command" => (OpError::UnknownCommand, "unknown_command"),
                "not_ready" => (OpError::NotServing, "worker_not_ready"),
                LEASE_LOST => (OpError::NotServing, "lease_lost_at_dispatch"),
                LEASE_REPLACED => (OpError::NotServing, "lease_replaced_at_dispatch"),
                // A call abandoned in the queue, by its deadline or its caller.
                CALLER_GONE => (OpError::Unwritten, "caller_gone"),
                STOP_BEGUN => (OpError::Channel, "stop_begun_at_dispatch"),
                _ => (OpError::Channel, "refused_by_worker"),
            }),
            Err(ExchangeError::Fenced) => Err((OpError::Channel, "stop_fence_up")),
            Err(ExchangeError::Closed) => Err((OpError::Channel, "exchange_closed")),
            Err(ExchangeError::Unknown) => Err((OpError::Channel, "outcome_unknown")),
            Err(_) => Err((OpError::Channel, "not_sendable")),
        }
    }

    fn claim_handoff(&self, params: &Value, phase: &Phase) -> Option<InFlightHandoff> {
        let mut pending = self.handoffs.lock().unwrap_or_else(PoisonError::into_inner);
        if pending
            .iter()
            .any(|request| !request.phase.is_abandoned() && request.params == *params)
        {
            return None;
        }
        let request = Arc::new(HandoffRequest {
            params: params.clone(),
            phase: phase.clone(),
        });
        pending.push(Arc::clone(&request));
        Some(InFlightHandoff {
            pending: Arc::clone(&self.handoffs),
            request,
        })
    }
}

struct HandoffRequest {
    params: Value,
    phase: Phase,
}

/// The exchange sequence owns the claim through the reply or its cancellation. The
/// caller timing out does not release a written claim, and a replacement generation has
/// its own set.
struct InFlightHandoff {
    pending: Arc<Mutex<Vec<Arc<HandoffRequest>>>>,
    request: Arc<HandoffRequest>,
}

impl Drop for InFlightHandoff {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|request| !Arc::ptr_eq(request, &self.request));
    }
}

/// Whether a call's caller holds a proven credential. A notice wake's and a composer op's do.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Admission {
    Admitted,
    NoticeWake,
    Composer,
    Bounded,
    BoundedPoll,
    Unadmitted,
    ReadOnly,
}

impl Admission {
    fn lease_refusal(self, lease: Option<&FenceCapture>) -> Option<&'static str> {
        let lease = lease?;
        match self {
            Self::Bounded => (!lease.is_current()).then_some(LEASE_REPLACED),
            Self::BoundedPoll => None,
            _ => lease.authority_lost().then_some(LEASE_LOST),
        }
    }
}

pub(super) struct Dispatch {
    phase: Phase,
    stop: StopFlag,
    deadline: Instant,
    lease: Option<FenceCapture>,
    admission: Admission,
}

impl Dispatch {
    pub(super) fn begin(self) -> Result<(), WorkerCallError> {
        // Check stop, the lease and the minimum budget, claim the frame, then write in the same
        // poll.
        if self.stop.is_set() {
            return Err(local_refusal(STOP_BEGUN));
        }
        if let Some(code) = self.admission.lease_refusal(self.lease.as_ref()) {
            return Err(local_refusal(code));
        }
        if self.deadline.saturating_duration_since(Instant::now()) < MIN_WRITE_BUDGET {
            self.phase.abandon();
        }
        if !self.phase.begin() {
            return Err(local_refusal(CALLER_GONE));
        }
        Ok(())
    }
}

/// A lent sequence held to the exchange's shorter bound. Admitted callers also use it
/// when the exchange, rather than the caller's deadline, should retire a wedged worker.
pub struct Unadmitted<C>(Lend<C>);

impl<C> Unadmitted<C> {
    pub(super) fn into_lend(self) -> Lend<C> {
        self.0
    }
}

/// The local refusal code of a call dispatched after its generation's stop. It never reaches
/// the wire.
const STOP_BEGUN: &str = "local_stop_begun";
/// The local refusal code of a call dispatched after its caller's lease was lost. It never
/// reaches the wire.
const LEASE_LOST: &str = "local_lease_lost";
/// A bounded writer's capture was lost, revoked or replaced before dispatch.
const LEASE_REPLACED: &str = "local_lease_not_current";
/// The local refusal code of a call dispatched after its deadline passed or its caller went
/// away. It never reaches the wire.
const CALLER_GONE: &str = "local_caller_gone";

/// A refusal raised before any frame is written; the exchange keeps refusals non-retiring.
fn local_refusal(code: &str) -> WorkerCallError {
    WorkerCallError::Refused(ErrorBody {
        code: code.to_owned(),
        message: "the call was refused before its frame was written".to_owned(),
    })
}

const QUEUED: u8 = 0;
const BEGUN: u8 = 1;
const ABANDONED: u8 = 2;

/// Whether a queued call began at dispatch or its caller gave up first. Exactly one side wins.
#[derive(Clone, Default)]
struct Phase(Arc<AtomicU8>);

impl Phase {
    fn is_abandoned(&self) -> bool {
        self.0.load(Ordering::SeqCst) == ABANDONED
    }

    /// Marks the call begun; false when its caller already gave up.
    fn begin(&self) -> bool {
        self.0
            .compare_exchange(QUEUED, BEGUN, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// Marks the call abandoned; false when it already began.
    fn abandon(&self) -> bool {
        self.0
            .compare_exchange(QUEUED, ABANDONED, Ordering::SeqCst, Ordering::SeqCst)
            .map_or_else(|current| current == ABANDONED, |_| true)
    }
}

/// Abandons a still-queued call when its invoke future is dropped.
struct AbandonOnDrop(Phase);

impl Drop for AbandonOnDrop {
    fn drop(&mut self) {
        self.0.abandon();
    }
}

/// The handle handlers and DAEMON BACK hold: the attached generation's client, if any.
pub struct WorkerOps<C = WorkerLink> {
    attached: watch::Receiver<Option<WorkerOpClient<C>>>,
    lease: Option<FenceCapture>,
}

impl<C> Clone for WorkerOps<C> {
    fn clone(&self) -> Self {
        Self {
            attached: self.attached.clone(),
            lease: self.lease.clone(),
        }
    }
}

impl<C: WorkerChannel + Send + 'static> WorkerOps<C> {
    pub fn new(current: watch::Receiver<Option<WorkerOpClient<C>>>) -> Self {
        Self {
            attached: current,
            lease: None,
        }
    }

    /// The same handle for one caller's effects: its calls are refused, with nothing written,
    /// once the lease `pool` holds for that caller now was lost.
    #[must_use]
    pub(crate) fn under_lease(&self, pool: &Pool) -> Self {
        self.with_capture(Some(pool.effective_capture()))
    }

    #[must_use]
    pub(crate) fn with_capture(&self, lease: Option<FenceCapture>) -> Self {
        Self {
            attached: self.attached.clone(),
            lease,
        }
    }

    pub(crate) async fn invoke_bounded(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        match self.current() {
            Some(client) => client.invoke_bounded(op, params, deadline).await,
            None => Err(OpError::NotServing),
        }
    }

    /// Whether the lease this handle was taken under was lost, so that no retry can succeed.
    pub(crate) fn lease_lost(&self) -> bool {
        self.lease
            .as_ref()
            .is_some_and(FenceCapture::authority_lost)
    }

    /// The attached generation's client, if any.
    pub fn current(&self) -> Option<WorkerOpClient<C>> {
        let mut client = self.attached.borrow().clone()?;
        client.lease.clone_from(&self.lease);
        Some(client)
    }

    pub(crate) fn mcp_inventory(&self) -> Option<Arc<McpInventory>> {
        let owner = self.attached.borrow();
        let client = owner.as_ref()?;
        if client.stop_flag().is_set() || !client.client.is_open() {
            return None;
        }
        client.mcp_inventory.clone()
    }

    pub(crate) fn serves_generation(&self, generation: u64) -> bool {
        self.attached.borrow().as_ref().is_some_and(|client| {
            client.generation() == generation
                && !client.stop_flag().is_set()
                && client.client.is_open()
        })
    }

    #[cfg(test)]
    pub(crate) async fn wait_for_attachment(&self) -> Result<(), watch::error::RecvError> {
        self.attached
            .clone()
            .wait_for(Option::is_some)
            .await
            .map(|_| ())
    }

    /// Invokes `op` on the attached generation; with none attached, answers
    /// [`OpError::NotServing`] without queueing anything.
    pub async fn invoke(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        match self.current() {
            Some(client) => client.invoke(op, params, deadline).await,
            None => Err(OpError::NotServing),
        }
    }

    /// [`Self::invoke`], waiting for a place in a full queue until `place_until`. `waited`
    /// learns of every wait, and a refusal names the check that made it.
    pub(crate) async fn invoke_with_place_until(
        &self,
        op: &str,
        params: Value,
        place_until: Instant,
        deadline: Instant,
        waited: &mut (dyn FnMut(Duration) + Send),
    ) -> Result<Value, (OpError, &'static str)> {
        let client = self.current().ok_or((OpError::NotServing, "not_serving"))?;
        client
            .call_with_place_until(
                op,
                params,
                place_until,
                deadline,
                Admission::Admitted,
                waited,
            )
            .await
    }

    /// [`WorkerOpClient::invoke_unadmitted`] on the attached generation; with none attached,
    /// answers [`OpError::NotServing`] without queueing anything.
    pub async fn invoke_unadmitted(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        match self.current() {
            Some(client) => client.invoke_unadmitted(op, params, deadline).await,
            None => Err(OpError::NotServing),
        }
    }

    /// Invoke an allowlisted read-only op on the attached generation.
    pub async fn invoke_read_only(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        match self.current() {
            Some(client) => client.invoke_read_only(op, params, deadline).await,
            None => Err(OpError::NotServing),
        }
    }
}

#[cfg(test)]
#[path = "worker_ops/tests.rs"]
pub(crate) mod tests;
