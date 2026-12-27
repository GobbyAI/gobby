//! The lifecycle op client: R6's typed calls to the worker over R4's exchange.
//!
//! Each call is one lent sequence on the generation's [`ExchangeClient`], so R4's driver stays
//! the one owner of the link. A call checks its generation's [`StopFlag`] before it is queued and
//! again at dispatch, with no await between that check and the frame's write, so no call
//! dispatched after a stop began writes a frame. A call already dispatched when the stop begins
//! is the stop's in-flight call; the stop drains it. A call's own deadline never cancels a write
//! in progress: a call that began and missed its deadline asks the supervisor to replace the
//! worker. The exchange alone bounds unadmitted calls, read-only calls, notice wakes and
//! composer ops. A call that carries its caller's lease ([`WorkerOps::under_lease`]) is refused
//! at the same two points once that lease was lost.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use gobby_core::postgres_pool::{FenceCapture, Pool};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout_at};

use super::worker_channel::WorkerLink;
pub use super::worker_exchange::StopFlag;
use super::worker_exchange::{
    ExchangeClient, ExchangeError, Lend, LendFuture, Request, Retire, lend, log_retire,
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

/// A typed client for one exchange generation.
pub struct WorkerOpClient<C = WorkerLink> {
    client: ExchangeClient<C>,
    stop: StopFlag,
    retire: mpsc::UnboundedSender<Retire>,
    generation: u64,
    /// The caller's lease, for calls that must not begin once it was lost.
    lease: Option<FenceCapture>,
}

impl<C> Clone for WorkerOpClient<C> {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            stop: self.stop.clone(),
            retire: self.retire.clone(),
            generation: self.generation,
            lease: self.lease.clone(),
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
        }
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
        self.call(op, params, deadline, Admission::NoticeWake).await
    }

    /// Invokes a composer op, answering by `deadline`. A call whose frame was written and that
    /// misses `deadline` answers [`OpError::Deadline`] and retires nothing: the late op still
    /// reaches the ledger. The exchange holds the frame to
    /// [`UNADMITTED_BOUND`](super::worker_exchange::UNADMITTED_BOUND) and retires the generation
    /// if it is still unanswered then.
    pub(crate) async fn invoke_composer(
        &self,
        op: ComposerOp,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        self.call(op.name(), params, deadline, Admission::Composer)
            .await
    }

    /// [`Self::invoke`], with the fixed class name of the check that refused the call: for a
    /// caller whose own answer hides the reason and who logs it instead, or who tries again on
    /// [`QUEUE_FULL`] alone.
    pub(crate) async fn invoke_classed(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, (OpError, &'static str)> {
        self.call_classed(op, params, deadline, Admission::Admitted)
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
        self.call_classed(op, params, deadline, admission)
            .await
            .map_err(|(error, _)| error)
    }

    /// [`Self::call`], with the fixed class name of the check that refused the call.
    async fn call_classed(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
        admission: Admission,
    ) -> Result<Value, (OpError, &'static str)> {
        if self.stop.is_set() {
            return Err((OpError::Channel, "stop_begun_at_queue"));
        }
        if lease_lost(self.lease.as_ref()) {
            return Err((OpError::NotServing, "lease_lost_at_queue"));
        }
        let phase = Phase::default();
        let guard = AbandonOnDrop(phase.clone());
        let dispatch = Dispatch {
            phase,
            stop: self.stop.clone(),
            deadline,
            lease: self.lease.clone(),
        };
        let request = if admission == Admission::ReadOnly {
            self.client
                .read_only_request(op, params, dispatch)
                .ok_or((OpError::Inadmissible, "inadmissible"))?
        } else {
            let sent_op = op.to_owned();
            let sequence = lend(move |channel: &mut C, session| -> LendFuture<'_> {
                Box::pin(async move {
                    dispatch.begin()?;
                    perform_recovery_invoke(channel, session, &sent_op, params).await
                })
            });
            if matches!(admission, Admission::Unadmitted | Admission::Composer) {
                Request::Unadmitted(Unadmitted(sequence))
            } else {
                Request::Lend(sequence)
            }
        };
        let reply = self
            .client
            .try_request(request)
            .map_err(|error| match error {
                ExchangeError::Busy => (OpError::Unwritten, QUEUE_FULL),
                _ => (OpError::Channel, "exchange_not_open"),
            })?;
        let Ok(outcome) = timeout_at(deadline, reply).await else {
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
            return Err((OpError::Deadline, "deadline_after_frame"));
        };
        match outcome {
            Ok(delivered) => Ok(delivered.reply),
            Err(ExchangeError::OpFailed(body)) => {
                Err((OpError::OpFailed(body.message), "op_failed"))
            }
            Err(ExchangeError::Refused(body)) => Err(match body.code.as_str() {
                "unknown_command" => (OpError::UnknownCommand, "unknown_command"),
                "not_ready" => (OpError::NotServing, "worker_not_ready"),
                LEASE_LOST => (OpError::NotServing, "lease_lost_at_dispatch"),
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
}

/// Whether a call's caller holds a proven credential. A notice wake's and a composer op's do.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Admission {
    Admitted,
    NoticeWake,
    Composer,
    Unadmitted,
    ReadOnly,
}

pub(super) struct Dispatch {
    phase: Phase,
    stop: StopFlag,
    deadline: Instant,
    lease: Option<FenceCapture>,
}

impl Dispatch {
    pub(super) fn begin(self) -> Result<(), WorkerCallError> {
        // Check stop, the lease and the minimum budget, claim the frame, then write in the same
        // poll.
        if self.stop.is_set() {
            return Err(local_refusal(STOP_BEGUN));
        }
        if lease_lost(self.lease.as_ref()) {
            return Err(local_refusal(LEASE_LOST));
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

/// A lent sequence held to the exchange's unadmitted bound. Only
/// [`WorkerOpClient::invoke_unadmitted`], whose caller's credential is not yet proven, and
/// [`WorkerOpClient::invoke_composer`], whose caller is admitted, build one.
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
/// The local refusal code of a call dispatched after its deadline passed or its caller went
/// away. It never reaches the wire.
const CALLER_GONE: &str = "local_caller_gone";

fn lease_lost(lease: Option<&FenceCapture>) -> bool {
    lease.is_some_and(FenceCapture::authority_lost)
}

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
        Self {
            attached: self.attached.clone(),
            lease: Some(pool.effective_capture()),
        }
    }

    /// Whether the lease this handle was taken under was lost, so that no retry can succeed.
    pub(crate) fn lease_lost(&self) -> bool {
        lease_lost(self.lease.as_ref())
    }

    /// The attached generation's client, if any.
    pub fn current(&self) -> Option<WorkerOpClient<C>> {
        let mut client = self.attached.borrow().clone()?;
        client.lease.clone_from(&self.lease);
        Some(client)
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
