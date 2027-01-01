//! One lease of the native communications owner: what starts with it, and how it ends
//! (`manager.py` `CommunicationsManager.start` and `stop`).

use std::sync::Arc;

use anyhow::Result;
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::write_fence::WriteFence;
use tokio::task::JoinHandle;
use tokio::time::{Duration, Instant, sleep, timeout_at};

use super::CommsActivation;
use super::outbound::{SendEnd, sqlstate};
use crate::lifecycle::backend::SupervisorExit;

/// The longest that each step of an end may take, in their order. With less time in all, each
/// step gets its share of what is left, so an early one cannot use up the time of a later one.
const TURNS: Duration = Duration::from_secs(2);
const SENDS: Duration = Duration::from_secs(2);
const RECORD: Duration = Duration::from_millis(500);
const CHANNELS: Duration = Duration::from_millis(500);
/// Left for the sockets, which close after the owner and by the same bound.
const SOCKETS: Duration = Duration::from_millis(250);

/// How often an end looks whether the lease was lost meanwhile.
const LOSS_CHECK: Duration = Duration::from_millis(50);

/// How a lease ends for what runs under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseEnd {
    /// Another daemon may hold the next lease: nothing more is sent or written.
    Lost,
    /// The services start again under the same lease.
    Kept,
    /// The daemon gives the lease up and starts nothing under another one.
    Ended,
}

impl LeaseEnd {
    /// The end that a lifetime's `outcome` means.
    pub fn of(outcome: &Result<SupervisorExit>) -> Self {
        match outcome {
            Ok(SupervisorExit::LeaseLost | SupervisorExit::Standby) => Self::Lost,
            Ok(SupervisorExit::RestartTerminals) => Self::Kept,
            Ok(
                SupervisorExit::Stopped | SupervisorExit::StopTerminals | SupervisorExit::Refused,
            )
            | Err(_) => Self::Ended,
        }
    }
}

/// The owner's work under one lease.
pub struct CommsLease {
    activation: Arc<CommsActivation>,
    /// The lease and its start. None when the pool no longer held the lease.
    started: Option<(FenceCapture, JoinHandle<()>)>,
}

impl CommsLease {
    /// Connects the stored channels and then binds the responder, in the background: a slow
    /// platform does not hold up the daemon's admission.
    pub fn start(activation: Arc<CommsActivation>, fence: WriteFence) -> Self {
        let Some(lease) = activation.sender().pool().capture_fence_for(&fence) else {
            tracing::warn!("the communications owner was given a lease its pool does not hold");
            return Self {
                activation,
                started: None,
            };
        };
        // Here and not in the task, so a start that is late cannot open either again.
        activation.sender().open();
        if let Some(responder) = activation.responder() {
            responder.open();
        }
        let owner = Arc::clone(&activation);
        let start = tokio::spawn(lease.clone().scope(async move {
            if let Err(error) = owner.runtime().start().await {
                tracing::error!(
                    sqlstate = sqlstate(&error),
                    "the communications channels did not start"
                );
                return;
            }
            if let Some(responder) = owner.responder() {
                responder.bind_lease(&fence).await;
            }
        }));
        Self {
            activation,
            started: Some((lease, start)),
        }
    }

    /// Ends the turns, then the accepted sends, then the channels, by `bound` at the latest.
    /// After a lost lease, also one lost during the end, all of it ends at once.
    pub async fn end(self, end: LeaseEnd, bound: Option<Instant>) {
        let Self {
            activation,
            started,
        } = self;
        let Some((lease, mut start)) = started else {
            return;
        };
        let latest = Instant::now() + TURNS + SENDS + RECORD + CHANNELS + SOCKETS;
        let by = bound.map_or(latest, |bound| bound.min(latest));
        // Neither a connect in progress nor a late bind outlives the lease.
        start.abort();
        let (sender, responder) = (activation.sender(), activation.responder());
        let lost = end == LeaseEnd::Lost || {
            let orderly = async {
                let turns = async {
                    aborted(&mut start).await;
                    match responder {
                        Some(responder) if end == LeaseEnd::Ended => responder.stop().await,
                        Some(responder) => responder.lose_lease().await,
                        None => {}
                    }
                };
                let most = share(by, TURNS, SENDS + RECORD + CHANNELS + SOCKETS);
                if timeout_at(most, turns).await.is_err() {
                    tracing::warn!("the chat turns did not stop in their time");
                }
                let cut = share(by, SENDS, RECORD + CHANNELS + SOCKETS);
                let record = cut + part(by, cut, RECORD, CHANNELS + SOCKETS);
                sender.close(SendEnd::Drain { cut, record }).await;
            };
            tokio::select! {
                biased;
                () = loss(&lease) => true,
                () = orderly => false,
            }
        };
        if lost {
            let turns = async {
                aborted(&mut start).await;
                if let Some(responder) = responder {
                    responder.lose_lease().await;
                }
            };
            let most = share(by, TURNS, CHANNELS + SOCKETS);
            let (turns, ()) = tokio::join!(timeout_at(most, turns), sender.close(SendEnd::Lost));
            if turns.is_err() {
                tracing::warn!("the chat turns did not stop in their time");
            }
        }
        let most = share(by, CHANNELS, SOCKETS);
        if timeout_at(most, activation.runtime().stop()).await.is_err() {
            tracing::warn!("the communications channels did not disconnect in their time");
        }
    }
}

/// Waits for an aborted task. Its panic, if any, has left its place in the log already.
async fn aborted(task: &mut JoinHandle<()>) {
    if !task.is_finished() {
        drop(task.await);
    }
}

/// Returns once the lease is lost.
async fn loss(lease: &FenceCapture) {
    while !lease.authority_lost() {
        sleep(LOSS_CHECK).await;
    }
}

/// When a step that starts now has to end: after `most`, or after its share of the time until
/// `by` that the steps after it, with `rest` in all, leave it.
fn share(by: Instant, most: Duration, rest: Duration) -> Instant {
    let now = Instant::now();
    now + part(by, now, most, rest)
}

fn part(by: Instant, from: Instant, most: Duration, rest: Duration) -> Duration {
    let left = by.saturating_duration_since(from);
    most.min(left.mul_f64(most.as_secs_f64() / (most + rest).as_secs_f64()))
}
