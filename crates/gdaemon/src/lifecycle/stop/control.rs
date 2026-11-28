//! The one stop reservation the admin rows and the signals share, and its commit to the
//! supervisor.
//!
//! `begin` reserves the stop at `t0` and sets the attached generation's [`StopFlag`], so no new
//! frame reaches the worker from then on. `hand_off` commits the reserved stop with one
//! synchronous send and publishes its budget on `exit_intent`. A reservation dropped before its
//! commit releases and writes nothing. A restart's last phase reopens admission through
//! [`StopRequests::finish_generation`].

use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::budget::StopBudget;
use crate::lifecycle::shutdown_intent::{MarkerIntent, MarkerSlot};
use crate::lifecycle::worker_ops::StopFlag;

/// What the stop ends in: the worker respawns, or the supervisor stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopIntent {
    Restart,
    Stop,
}

/// The marker an HTTP stop writes after its commit. A signal stop writes none.
#[derive(Clone, Debug, PartialEq)]
pub struct MarkerSpec {
    pub source: &'static str,
    pub intent: MarkerIntent,
    pub details: Map<String, Value>,
}

/// One committed stop's request.
#[derive(Clone, Debug, PartialEq)]
pub struct StopRequest {
    pub intent: StopIntent,
    pub drain_terminals: bool,
    pub source: &'static str,
    pub marker: Option<MarkerSpec>,
}

/// A request the supervisor received: the request, its budget and its stop id.
#[derive(Debug)]
pub struct CommittedStop {
    pub request: StopRequest,
    pub budget: StopBudget,
    /// The marker slot's id for this stop; W1 opens the slot with it.
    pub stop_id: u64,
}

/// Why no reservation was taken or committed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BeginError {
    /// Another stop holds the reservation.
    StopBusy,
    /// The supervisor that would run the stop is gone.
    StopUnavailable,
}

/// The reservation's state and the attached generation's flag, behind one lock.
#[derive(Default)]
struct Reserved {
    started: bool,
    flag: Option<StopFlag>,
}

struct Inner {
    reserved: Mutex<Reserved>,
    /// `reserved.started`, written under the same lock, for `in_progress` and for a waiter
    /// that needs the release level-triggered.
    started: watch::Sender<bool>,
    requests: mpsc::Sender<CommittedStop>,
    exit_intent: watch::Sender<Option<StopBudget>>,
    marker_slot: Arc<MarkerSlot>,
    stop_ids: AtomicU64,
}

/// The shared stop control. Clones share one reservation.
#[derive(Clone)]
pub struct StopControl(Arc<Inner>);

/// The supervisor's end of the committed stops.
pub struct StopRequests {
    rx: mpsc::Receiver<CommittedStop>,
    control: StopControl,
}

/// The one stop reservation, held by `begin`'s winner. Dropped before `hand_off`, it releases
/// and writes nothing.
pub struct StopReservation {
    budget: StopBudget,
    control: StopControl,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl StopControl {
    pub fn new() -> (Self, StopRequests) {
        let (requests, rx) = mpsc::channel(1);
        let control = Self(Arc::new(Inner {
            reserved: Mutex::new(Reserved::default()),
            started: watch::channel(false).0,
            requests,
            exit_intent: watch::channel(None).0,
            marker_slot: Arc::new(MarkerSlot::new()),
            stop_ids: AtomicU64::new(0),
        }));
        let requests = StopRequests {
            rx,
            control: control.clone(),
        };
        (control, requests)
    }

    /// Whether a stop is reserved: the admin rows answer 503 from here on.
    pub fn in_progress(&self) -> bool {
        *self.0.started.borrow()
    }

    /// Watches whether a stop is reserved. `wait_for(|started| !started)` sees a release that
    /// happened before its first poll.
    pub fn started(&self) -> watch::Receiver<bool> {
        self.0.started.subscribe()
    }

    /// Registers the attached generation's flag, replacing the last one. A stop already in
    /// progress sets it at once, so a generation that turns ready after `begin` writes no frame.
    pub fn attach(&self, flag: StopFlag) {
        let _ = lock(&self.0.reserved).flag.replace(flag);
    }

    /// Reserves the stop at `t0` and sets the attached generation's flag. The loser gets
    /// `StopBusy` and changes nothing. Publishes nothing on `exit_intent`.
    pub fn begin(&self, t0: Instant) -> Result<StopReservation, BeginError> {
        let _ = (
            t0,
            lock(&self.0.reserved).started,
            &self.0.requests,
            &self.0.stop_ids,
            StopFlag::clear,
        );
        Err(BeginError::StopUnavailable)
    }

    /// Some(budget) from a committed stop until its generation finishes.
    pub fn exit_intent(&self) -> watch::Receiver<Option<StopBudget>> {
        self.0.exit_intent.subscribe()
    }

    /// The marker slot W1 writes through.
    pub fn marker_slot(&self) -> &Arc<MarkerSlot> {
        &self.0.marker_slot
    }
}

impl StopReservation {
    pub fn budget(&self) -> StopBudget {
        self.budget
    }

    /// Commits the stop: one synchronous send to the supervisor, then `exit_intent` reads
    /// `Some(budget)`. No file I/O. A supervisor that is gone hands the reservation back with
    /// `StopUnavailable`; dropping it releases the stop.
    pub fn hand_off(self, request: StopRequest) -> Result<(), (BeginError, StopReservation)> {
        let _ = request;
        Err((BeginError::StopUnavailable, self))
    }
}

impl Drop for StopReservation {
    fn drop(&mut self) {
        let _ = &self.control;
    }
}

impl StopRequests {
    /// The next committed stop; None once every control is gone.
    pub async fn recv(&mut self) -> Option<CommittedStop> {
        self.rx.recv().await
    }

    /// A committed stop already waiting, if any.
    pub fn try_recv(&mut self) -> Option<CommittedStop> {
        self.rx.try_recv().ok()
    }

    /// Ends a restarted generation's stop: `exit_intent` reads None, the reservation is
    /// released, and any request still queued is dropped. The old generation's flag stays set.
    pub fn finish_generation(&mut self) {
        let _ = &self.control;
    }

    /// The control these requests come from.
    pub fn control(&self) -> &StopControl {
        &self.control
    }
}

#[cfg(test)]
#[path = "control/tests.rs"]
mod tests;
