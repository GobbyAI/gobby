//! The worker exchange: the one steady-state owner of a generation's worker link.
//!
//! At the supervisor's `Ready` arm the generation's link and session move into an
//! [`ExchangeDriver`], one task per generation. Every later caller reaches the worker through a
//! cloneable [`ExchangeClient`] over a bounded queue, so exactly one exchange is ever in flight
//! on the link. An ambiguous outcome (a lost or late reply, or a periodic `op_failed`) retires
//! the generation: queued requests are answered [`ExchangeError::Closed`] with no frame, and one
//! [`Retire`] goes to the supervisor, which replaces the worker. Nothing is ever replayed on a
//! generation's link.

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::mpsc;

use super::worker_channel::WorkerLink;
use super::worker_handshake::{
    COMMAND_REPLY_DEADLINE, ErrorBody, WorkerCallError, WorkerChannel, WorkerSession,
};
use crate::periodic::{Delivered, PeriodicRequest, PortError, PortFuture, WorkerPort};

/// Unbegun requests the queue holds. The one in-flight request is not counted.
pub const QUEUE_DEPTH: usize = 4;
/// The reply deadline of `periodic.schedule`, `periodic.start` and `periodic.poll`.
pub const PERIODIC_DEADLINE: Duration = Duration::from_secs(30);
/// The reply deadline of any other op invocation: the worker command deadline.
pub const INVOKE_DEADLINE: Duration = COMMAND_REPLY_DEADLINE;
/// The deadline of a whole lent sequence.
pub const LEND_DEADLINE: Duration = Duration::from_secs(300);
/// At drain, the in-flight request runs at most this long past the drain.
pub const DRAIN_BOUND: Duration = Duration::from_secs(30);
/// Lease loss aborts the in-flight request and joins the driver within this bound.
pub const LEASE_LOSS_BOUND: Duration = Duration::from_secs(5);

/// The exchange's request to the supervisor to replace `generation`'s worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retire {
    pub generation: u64,
}

/// Whether `retire` names the attached generation. A Retire from a replaced generation is
/// stale and never touches its successor.
pub fn retire_applies(_retire: Retire, _attached: Option<u64>) -> bool {
    false
}

/// Where a generation's exchange is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExchangeState {
    /// Requests queue, up to [`QUEUE_DEPTH`].
    Open,
    /// Admission is closed and the one in-flight request is finishing.
    Draining,
    /// The driver ended after a drain with no ambiguous outcome.
    Closed,
    /// An ambiguous outcome or lease loss ended the generation; a [`Retire`] was sent.
    Retired,
}

/// Why a request produced no reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExchangeError {
    /// The queue was full. Nothing was sent.
    Busy,
    /// The exchange is draining, closed or retired, and the request had not begun. Nothing was
    /// sent.
    Closed,
    /// A `periodic.start`'s iteration budget was spent when its frame would have been written.
    /// Nothing was sent.
    Expired,
    /// The worker refused the request before any effect.
    Refused(ErrorBody),
    /// The op ran and raised; it may have had a partial effect. From a `periodic.*` op it is
    /// ambiguous: the generation is retired, and through [`WorkerPort`] it is
    /// [`PortError::Unknown`].
    OpFailed(ErrorBody),
    /// The outcome is ambiguous; the generation is retired.
    Unknown,
}

/// One lent sequence's future: it borrows the link and the session for its whole run.
pub type LendFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, WorkerCallError>> + Send + 'a>>;

/// A bounded sequence that runs with `&mut` access to the link and the session.
pub type Lend<C> =
    Box<dyn for<'a> FnOnce(&'a mut C, &'a mut WorkerSession) -> LendFuture<'a> + Send>;

/// Boxes `sequence` as a [`Lend`].
pub fn lend<C, F>(sequence: F) -> Lend<C>
where
    F: for<'a> FnOnce(&'a mut C, &'a mut WorkerSession) -> LendFuture<'a> + Send + 'static,
{
    Box::new(sequence)
}

/// One request to the worker.
pub enum Request<C = WorkerLink> {
    /// A `periodic.*` op, held to [`PERIODIC_DEADLINE`].
    Periodic(PeriodicRequest),
    /// Any other op, held to [`INVOKE_DEADLINE`].
    Invoke { op: String, params: Value },
    /// A lent sequence, held to [`LEND_DEADLINE`] as a whole.
    Lend(Lend<C>),
}

/// One accepted request's outcome.
pub type ReplyFuture = Pin<Box<dyn Future<Output = Result<Delivered, ExchangeError>> + Send>>;

/// A cloneable handle to one generation's exchange.
pub struct ExchangeClient<C = WorkerLink> {
    channel: PhantomData<fn(C)>,
}

impl<C> Clone for ExchangeClient<C> {
    fn clone(&self) -> Self {
        Self {
            channel: PhantomData,
        }
    }
}

impl<C: WorkerChannel + Send + 'static> ExchangeClient<C> {
    /// Queues `request`. Returns [`ExchangeError::Busy`] when the queue is full and
    /// [`ExchangeError::Closed`] once the exchange is draining, closed or retired.
    pub fn try_request(&self, _request: Request<C>) -> Result<ReplyFuture, ExchangeError> {
        Ok(Box::pin(async { Err(ExchangeError::Closed) }))
    }
}

impl<C: WorkerChannel + Send + 'static> WorkerPort for ExchangeClient<C> {
    fn request(&self, _request: PeriodicRequest) -> PortFuture {
        Box::pin(async { Err(PortError::Closed) })
    }
}

/// The owner of one generation's link and session.
pub struct ExchangeDriver {
    generation: u64,
    _retire: mpsc::UnboundedSender<Retire>,
}

impl ExchangeDriver {
    /// Moves `channel` and `session` into a new driver task and returns it with its client.
    /// An ambiguous outcome sends one [`Retire`] on `retire`.
    pub fn spawn<C: WorkerChannel + Send + 'static>(
        _channel: C,
        session: WorkerSession,
        retire: mpsc::UnboundedSender<Retire>,
    ) -> (Self, ExchangeClient<C>) {
        (
            Self {
                generation: session.generation(),
                _retire: retire,
            },
            ExchangeClient {
                channel: PhantomData,
            },
        )
    }

    /// The generation this driver serves.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Where the exchange is now.
    pub fn state(&self) -> ExchangeState {
        ExchangeState::Open
    }

    /// Closes admission, answers every unbegun request `Closed`, holds the in-flight request
    /// to the earlier of its deadline and [`DRAIN_BOUND`], and joins the driver task. Returns
    /// the final state: `Closed`, or `Retired` when the in-flight request was cut.
    pub async fn drain(self) -> ExchangeState {
        ExchangeState::Open
    }

    /// Retires the generation: answers every unbegun request `Closed`, aborts the in-flight
    /// request, sends one [`Retire`] and joins the driver task within [`LEASE_LOSS_BOUND`].
    pub async fn lease_lost(self) -> ExchangeState {
        ExchangeState::Open
    }
}

#[cfg(test)]
#[path = "worker_exchange/tests.rs"]
mod tests;
