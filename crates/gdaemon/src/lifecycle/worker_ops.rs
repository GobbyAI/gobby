//! The lifecycle op client: R6's typed calls to the worker over R4's exchange.
//!
//! Each call is one lent sequence on the generation's [`ExchangeClient`], so R4's driver stays
//! the one owner of the link. A call checks its generation's [`StopFlag`] before it is queued and
//! again at dispatch, with no await between that check and the frame's write, so no call
//! dispatched after a stop began writes a frame. A call already dispatched when the stop begins
//! is the stop's in-flight call; the stop drains it. A call's own deadline never cancels a write
//! in progress: a call that began and missed its deadline asks the supervisor to replace the
//! worker.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout_at};

use super::worker_channel::WorkerLink;
use super::worker_exchange::{ExchangeClient, ExchangeError, LendFuture, Request, Retire, lend};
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
    /// The call's deadline passed first.
    Deadline,
    /// The exchange cannot take the call: a stop has begun, or it is closed, full or lost.
    Channel,
}

/// One exchange generation's stop signal. Set once, it refuses every later call of that
/// generation; the next generation gets a fresh flag.
#[derive(Debug, Clone, Default)]
pub struct StopFlag(Arc<AtomicBool>);

impl StopFlag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// A typed client for one exchange generation.
pub struct WorkerOpClient<C = WorkerLink> {
    client: ExchangeClient<C>,
    stop: StopFlag,
    retire: mpsc::UnboundedSender<Retire>,
    generation: u64,
}

impl<C> Clone for WorkerOpClient<C> {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            stop: self.stop.clone(),
            retire: self.retire.clone(),
            generation: self.generation,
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
        }
    }

    /// The exchange generation this client calls.
    pub fn generation(&self) -> u64 {
        self.generation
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
        if self.stop.is_set() {
            return Err(OpError::Channel);
        }
        let phase = Phase::default();
        let guard = AbandonOnDrop(phase.clone());
        let stop = self.stop.clone();
        let op = op.to_owned();
        let sequence = lend(move |channel: &mut C, session| -> LendFuture<'_> {
            Box::pin(async move {
                // The stop and deadline checks, the begin and the frame's write share one
                // poll, with no await between them.
                if stop.is_set() {
                    return Err(local_refusal(STOP_BEGUN));
                }
                // A deadline that passed in the queue abandons the call even when its caller
                // has not been polled since.
                if Instant::now() >= deadline {
                    phase.abandon();
                }
                if !phase.begin() {
                    return Err(local_refusal(CALLER_GONE));
                }
                perform_recovery_invoke(channel, session, &op, params).await
            })
        });
        let reply = self
            .client
            .try_request(Request::Lend(sequence))
            .map_err(|_| OpError::Channel)?;
        let Ok(outcome) = timeout_at(deadline, reply).await else {
            if !guard.0.abandon() {
                // The frame was written and its outcome is unknown: the worker is replaced.
                let _ = self.retire.send(Retire {
                    generation: self.generation,
                });
            }
            return Err(OpError::Deadline);
        };
        match outcome {
            Ok(delivered) => Ok(delivered.reply),
            Err(ExchangeError::OpFailed(body)) => Err(OpError::OpFailed(body.message)),
            Err(ExchangeError::Refused(body)) => Err(match body.code.as_str() {
                "unknown_command" => OpError::UnknownCommand,
                "not_ready" => OpError::NotServing,
                // A call abandoned in the queue, by its deadline or its caller.
                CALLER_GONE => OpError::Deadline,
                _ => OpError::Channel,
            }),
            Err(_) => Err(OpError::Channel),
        }
    }
}

/// The local refusal code of a call dispatched after its generation's stop. It never reaches
/// the wire.
const STOP_BEGUN: &str = "local_stop_begun";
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
pub struct WorkerOps<C = WorkerLink>(watch::Receiver<Option<WorkerOpClient<C>>>);

impl<C> Clone for WorkerOps<C> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<C: WorkerChannel + Send + 'static> WorkerOps<C> {
    pub fn new(current: watch::Receiver<Option<WorkerOpClient<C>>>) -> Self {
        Self(current)
    }

    /// The attached generation's client, if any.
    pub fn current(&self) -> Option<WorkerOpClient<C>> {
        self.0.borrow().clone()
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
}

#[cfg(test)]
#[path = "worker_ops/tests.rs"]
mod tests;
