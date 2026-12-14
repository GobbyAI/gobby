//! In-process waits for a completion: an agent run or a pipeline execution.
//!
//! A delivery in this process releases its waiters. A completion that ends elsewhere reaches
//! them through its durable row, which each waiter reads when it starts and every five seconds.

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::time::Duration;

use gobby_core::route_family::BoxFut;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

const RECHECK: Duration = Duration::from_secs(5);
/// Stands in for no timeout, because the clock cannot add an unbounded one.
const UNBOUNDED: Duration = Duration::from_secs(60 * 60 * 24 * 365 * 30);

/// What the durable row says about a completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DurableCompletion {
    Pending,
    Missing,
    Settled(Value),
}

/// The durable row could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletionUnread;

/// Reads the durable row of one kind of completion.
pub trait CompletionRead: Send + Sync {
    fn read(&self, completion_id: Uuid) -> BoxFut<'_, Result<DurableCompletion, CompletionUnread>>;
}

/// Why a wait ended without a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitFailure {
    Missing,
    TimedOut,
}

/// The waits in progress in this process.
#[derive(Debug, Default)]
pub struct CompletionWaiter {
    waits: Mutex<Waits>,
}

#[derive(Debug, Default)]
struct Waits {
    next_id: u64,
    by_completion: HashMap<Uuid, Vec<(u64, oneshot::Sender<Value>)>>,
}

/// One wait, which leaves the table when it ends for any reason.
struct Wait<'a> {
    waiter: &'a CompletionWaiter,
    completion_id: Uuid,
    id: u64,
    delivered: oneshot::Receiver<Value>,
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        let mut waits = self.waiter.waits();
        if let Some(waiting) = waits.by_completion.get_mut(&self.completion_id) {
            waiting.retain(|(id, _)| *id != self.id);
            if waiting.is_empty() {
                waits.by_completion.remove(&self.completion_id);
            }
        }
    }
}

impl CompletionWaiter {
    /// Waits for the delivery or the durable row, whichever answers first. A delivery that is
    /// ready wins over a row read at the same moment.
    ///
    /// A read that fails counts as pending and is made again at the next recheck.
    ///
    /// # Errors
    ///
    /// [`WaitFailure::Missing`] when any read finds no row, and [`WaitFailure::TimedOut`] at the
    /// deadline, which also ends a read in progress.
    pub async fn wait(
        &self,
        completion_id: Uuid,
        timeout: Option<Duration>,
        durable: &dyn CompletionRead,
    ) -> Result<Value, WaitFailure> {
        let deadline = Instant::now() + timeout.unwrap_or(UNBOUNDED).min(UNBOUNDED);
        let mut wait = self.register(completion_id);
        loop {
            let mut read = durable.read(completion_id);
            let answer = timeout_at(
                deadline,
                poll_fn(|cx| {
                    let row = read.as_mut().poll(cx);
                    // Polled after the row, so a delivery made during the read wins.
                    match Pin::new(&mut wait.delivered).poll(cx) {
                        Poll::Ready(Ok(result)) => {
                            Poll::Ready(Ok(DurableCompletion::Settled(result)))
                        }
                        _ => row,
                    }
                }),
            )
            .await
            .map_err(|_| WaitFailure::TimedOut)?;
            match answer {
                Ok(DurableCompletion::Settled(result)) => return Ok(result),
                Ok(DurableCompletion::Missing) => return Err(WaitFailure::Missing),
                Ok(DurableCompletion::Pending) | Err(CompletionUnread) => {}
            }
            let recheck = Instant::now() + RECHECK;
            if let Ok(Ok(result)) = timeout_at(recheck.min(deadline), &mut wait.delivered).await {
                return Ok(result);
            }
            if recheck >= deadline {
                return Err(WaitFailure::TimedOut);
            }
        }
    }

    /// Releases every wait on this completion with the result, and returns how many there were.
    pub fn notify(&self, completion_id: Uuid, result: &Value) -> usize {
        let waiting = self
            .waits()
            .by_completion
            .remove(&completion_id)
            .unwrap_or_default();
        waiting
            .into_iter()
            .filter_map(|(_, deliver)| deliver.send(result.clone()).ok())
            .count()
    }

    fn register(&self, completion_id: Uuid) -> Wait<'_> {
        let (deliver, delivered) = oneshot::channel();
        let mut waits = self.waits();
        let id = waits.next_id;
        waits.next_id += 1;
        waits
            .by_completion
            .entry(completion_id)
            .or_default()
            .push((id, deliver));
        Wait {
            waiter: self,
            completion_id,
            id,
            delivered,
        }
    }

    fn waits(&self) -> MutexGuard<'_, Waits> {
        self.waits.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
