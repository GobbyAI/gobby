//! The lifecycle op client: R6's typed calls to the worker over R4's exchange.
//!
//! Each call is one lent sequence on the generation's [`ExchangeClient`], so R4's driver stays
//! the one owner of the link. A call checks its generation's [`StopFlag`] before it is queued and
//! again at dispatch, with no await between that check and the frame's write, so no frame is
//! written once a stop has begun. A call's own deadline never cancels a write in progress: a
//! call that began and missed its deadline asks the supervisor to replace the worker.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::worker_channel::WorkerLink;
use super::worker_exchange::{ExchangeClient, Retire};
use super::worker_handshake::WorkerChannel;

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

    /// Invokes `op` with `params`, answering by `deadline`.
    pub async fn invoke(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        let _ = (&self.client, &self.stop, &self.retire, op, params, deadline);
        Err(OpError::NotServing)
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

    /// Invokes `op` on the attached generation; with none attached, answers
    /// [`OpError::NotServing`] without queueing anything.
    pub async fn invoke(
        &self,
        op: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, OpError> {
        let _ = (&self.0, op, params, deadline);
        Err(OpError::Channel)
    }
}

#[cfg(test)]
#[path = "worker_ops/tests.rs"]
mod tests;
