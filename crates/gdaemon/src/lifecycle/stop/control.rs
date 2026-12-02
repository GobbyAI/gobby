//! The one stop reservation the admin rows and the signals share, and its commit to the
//! supervisor.
//!
//! `begin` reserves the stop at `t0` and sets the attached generation's [`StopFlag`], so no new
//! frame reaches the worker from then on. `hand_off` commits the reserved stop with one
//! synchronous send and publishes its budget on `exit_intent`. A reservation dropped before its
//! commit releases and writes nothing. A restart's last phase reopens admission through
//! [`StopRequests::finish_generation`].

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::budget::{self, StopBudget};
use crate::admin_lifecycle::handlers::RestartTicket;
use crate::admin_lifecycle::ports::HandoffGuard;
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
    pub(crate) ticket: Option<RestartTicket>,
    pub(crate) handoff_guard: Option<HandoffGuard>,
}

/// Why no reservation was taken or committed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BeginError {
    /// Another stop holds the reservation.
    StopBusy,
    /// The supervisor that would run the stop is gone.
    StopUnavailable,
    /// The admission the claim entered under ended before its commit: its generation was
    /// replaced or ended, or its lease lifetime ended.
    Superseded,
}

/// The admission a lifecycle claim entered under: the attached generation and the lease
/// lifetime current at its entry. A commit is refused once either has changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmittedUnder(u64);

/// The reservation's state and the attached generation's flag, behind one lock.
#[derive(Default)]
struct Reserved {
    started: bool,
    flag: Option<StopFlag>,
    /// Advances each time a generation is attached or ended and at each lease lifetime's start
    /// and end, so an identity taken before any of them no longer matches.
    admission: u64,
}

struct Inner {
    reserved: Mutex<Reserved>,
    /// `reserved.started`, written under the same lock, for `in_progress` and for a waiter
    /// that needs the release level-triggered.
    started: watch::Sender<bool>,
    requests: mpsc::Sender<CommittedStop>,
    exit_intent: watch::Sender<Option<StopBudget>>,
    handoff_guard: Mutex<Option<HandoffGuard>>,
    marker_slot: Arc<MarkerSlot>,
    stop_ids: AtomicU64,
    reexec: AtomicBool,
    /// Each budget's worker wait from SIGTERM.
    worker_wait: Duration,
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
    committed: bool,
    ticket: Option<RestartTicket>,
    handoff_guard: Option<HandoffGuard>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl StopControl {
    pub fn new() -> (Self, StopRequests) {
        Self::waiting(budget::WORKER_WAIT)
    }

    /// A control whose stops wait `worker_wait` for the worker after SIGTERM.
    pub(crate) fn waiting(worker_wait: Duration) -> (Self, StopRequests) {
        let (requests, rx) = mpsc::channel(1);
        let control = Self(Arc::new(Inner {
            reserved: Mutex::new(Reserved::default()),
            started: watch::channel(false).0,
            requests,
            exit_intent: watch::channel(None).0,
            handoff_guard: Mutex::new(None),
            marker_slot: Arc::new(MarkerSlot::new()),
            stop_ids: AtomicU64::new(0),
            reexec: AtomicBool::new(false),
            worker_wait,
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
        let mut reserved = lock(&self.0.reserved);
        if reserved.started {
            flag.set();
        }
        reserved.flag = Some(flag);
        reserved.admission += 1;
    }

    /// The admission a lifecycle claim enters under, taken before its readiness check.
    pub fn admitted_under(&self) -> AdmittedUnder {
        AdmittedUnder(lock(&self.0.reserved).admission)
    }

    /// Ends the current admission: a generation ended, or a lease lifetime began or ended. A
    /// claim that entered before this call can no longer commit.
    pub fn retire_admission(&self) {
        lock(&self.0.reserved).admission += 1;
    }

    /// Reserves the stop at `t0` and sets the attached generation's flag. The loser gets
    /// `StopBusy` and changes nothing. Publishes nothing on `exit_intent`.
    pub fn begin(&self, t0: Instant) -> Result<StopReservation, BeginError> {
        self.reserve(t0, None)
    }

    /// [`Self::begin`] for a claim that entered under `admitted`. Once that admission has
    /// ended it answers `Superseded` and changes nothing. The comparison and the reservation
    /// share one critical section.
    pub fn begin_admitted(
        &self,
        t0: Instant,
        admitted: AdmittedUnder,
    ) -> Result<StopReservation, BeginError> {
        self.reserve(t0, Some(admitted))
    }

    fn reserve(
        &self,
        t0: Instant,
        admitted: Option<AdmittedUnder>,
    ) -> Result<StopReservation, BeginError> {
        let mut reserved = lock(&self.0.reserved);
        if reserved.started {
            return Err(BeginError::StopBusy);
        }
        if admitted.is_some_and(|AdmittedUnder(admission)| admission != reserved.admission) {
            return Err(BeginError::Superseded);
        }
        reserved.started = true;
        if let Some(flag) = &reserved.flag {
            flag.set();
        }
        self.0.started.send_replace(true);
        Ok(StopReservation {
            budget: StopBudget {
                worker_wait: self.0.worker_wait,
                ..StopBudget::starting(t0)
            },
            control: self.clone(),
            committed: false,
            ticket: None,
            handoff_guard: None,
        })
    }

    /// Reserves a signal's stop at `t0`, its arrival, and commits it at once with no marker. A
    /// stop another caller reserved is that caller's, and without a supervisor there is none
    /// to commit, so either drops the signal's.
    pub(crate) fn commit_signal(&self, t0: Instant) {
        if let Ok(reservation) = self.begin(t0) {
            drop(reservation.hand_off(StopRequest {
                intent: StopIntent::Stop,
                drain_terminals: false,
                source: "signal",
                marker: None,
            }));
        }
    }

    /// Some(budget) from a committed stop until its generation finishes.
    pub fn exit_intent(&self) -> watch::Receiver<Option<StopBudget>> {
        self.0.exit_intent.subscribe()
    }

    /// Logs one teardown phase at its end. Without a committed stop it logs nothing.
    pub(crate) fn teardown_phase(&self, name: &str) {
        if self.0.exit_intent.borrow().is_some() {
            super::phase(name);
        }
    }

    pub(crate) fn park_handoff_guard(&self, guard: HandoffGuard) {
        *lock(&self.0.handoff_guard) = Some(guard);
    }

    pub(crate) fn take_handoff_guard(&self) -> Option<HandoffGuard> {
        lock(&self.0.handoff_guard).take()
    }

    /// Asks for the process to re-execute once serve has ended.
    pub(crate) fn request_reexec(&self) {
        self.0.reexec.store(true, Ordering::Release);
    }

    pub(crate) fn reexec_requested(&self) -> bool {
        self.0.reexec.load(Ordering::Acquire)
    }

    /// The marker slot W1 writes through.
    pub fn marker_slot(&self) -> &Arc<MarkerSlot> {
        &self.0.marker_slot
    }
}

impl StopReservation {
    /// Carries a restart's admission ticket to the supervisor's generation end.
    pub(crate) fn with_ticket(mut self, ticket: RestartTicket) -> Self {
        self.ticket = Some(ticket);
        self
    }

    pub(crate) fn with_guard(mut self, guard: HandoffGuard) -> Self {
        self.handoff_guard = Some(guard);
        self
    }

    pub fn budget(&self) -> StopBudget {
        self.budget
    }

    /// Commits the stop: one synchronous send to the supervisor, then `exit_intent` reads
    /// `Some(budget)`. No file I/O. A supervisor that is gone hands the reservation back with
    /// `StopUnavailable`; dropping it releases the stop.
    pub fn hand_off(mut self, request: StopRequest) -> Result<(), (BeginError, StopReservation)> {
        let inner = &self.control.0;
        // Under the reservation lock, so a finish_generation never interleaves a commit.
        let reserved = lock(&inner.reserved);
        let stop_id = inner.stop_ids.fetch_add(1, Ordering::Relaxed) + 1;
        let committed = CommittedStop {
            request,
            budget: self.budget,
            stop_id,
            ticket: self.ticket.take(),
            handoff_guard: self.handoff_guard.take(),
        };
        if inner.requests.try_send(committed).is_err() {
            drop(reserved);
            return Err((BeginError::StopUnavailable, self));
        }
        inner.exit_intent.send_replace(Some(self.budget));
        drop(reserved);
        self.committed = true;
        Ok(())
    }
}

impl Drop for StopReservation {
    /// An unhanded reservation releases the stop and lifts the attached generation's fence.
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let inner = &self.control.0;
        let mut reserved = lock(&inner.reserved);
        reserved.started = false;
        if let Some(flag) = &reserved.flag {
            flag.clear();
        }
        inner.started.send_replace(false);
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
        let inner = &self.control.0;
        // One critical section: a stop that begins after the release is never drained here.
        let mut reserved = lock(&inner.reserved);
        while self.rx.try_recv().is_ok() {}
        inner.exit_intent.send_replace(None);
        reserved.started = false;
        inner.started.send_replace(false);
    }

    /// The control these requests come from.
    pub fn control(&self) -> &StopControl {
        &self.control
    }
}

#[cfg(test)]
#[path = "control/tests.rs"]
mod tests;
