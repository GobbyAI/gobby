//! The Rust-mode stop driver: one committed stop's worker phases, W0 to W5, run inside the
//! supervise loop's stop arm, and the same stop with no worker alive.
//!
//! W0 takes the fenced generation's exchange driver. W1 writes an HTTP stop's marker under its
//! deadline and the marker slot, and a signal stop writes none. W2 sends SIGTERM whatever the
//! write's outcome and waits for the leader up to the worker deadline, while the exchange drains
//! beside it, so a call in flight still gets the worker's reply. W3 sweeps the group and reaps.
//! W5 reads the marker as the base loop does; an HTTP stop then follows its committed intent, a
//! signal stop the marker read at exit.

use std::convert::Infallible;
use std::pin::pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{io, path::Path, sync::Arc};

use anyhow::Result;
use serde_json::{Map, Value};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};

use super::{BackendChild, BackendStatus, BackendSupervisor, Pulse, SupervisorExit};
use crate::lifecycle::shutdown_intent::{
    Intent, IntentMarker, MarkerIntent, MarkerSlot, Published, close_slot, open_slot,
    publish_intent,
};
use crate::lifecycle::stop::budget::{MARKER_IO, StopBudget};
use crate::lifecycle::stop::control::{
    CommittedStop, MarkerSpec, StopIntent, StopRequest, StopRequests,
};
use crate::lifecycle::worker_exchange::ExchangeDriver;
use crate::startup::progress::shared;

/// How long the driver waits to close the marker slot. A writer still holding the slot's lock
/// then is inside its renames on a stalled file system, and its stop never respawns.
const SLOT_CLOSE: Duration = Duration::from_millis(50);

/// How W1 publishes a committed stop's marker. Production's binding calls `publish_intent`; a
/// test binding can delay, fail or stall the write.
pub trait MarkerPublish: Send + Sync {
    /// Publishes the marker of the stop `stop_id` while `slot` is open for it. Blocking.
    fn publish(
        &self,
        home: &Path,
        slot: &MarkerSlot,
        stop_id: u64,
        source: &str,
        intent: MarkerIntent,
        details: Option<Map<String, Value>>,
    ) -> io::Result<Published>;
}

/// Production's binding: Python's two marker files, through `publish_intent`.
pub(super) struct FsMarkerPublish;

impl MarkerPublish for FsMarkerPublish {
    fn publish(
        &self,
        home: &Path,
        slot: &MarkerSlot,
        stop_id: u64,
        source: &str,
        intent: MarkerIntent,
        details: Option<Map<String, Value>>,
    ) -> io::Result<Published> {
        publish_intent(home, slot, stop_id, source, intent, details)
    }
}

/// How a committed stop ends the attached generation.
pub(super) enum StopEnd {
    /// The supervisor exits.
    Exit(SupervisorExit),
    /// A restart finished its generation; the next worker spawns.
    Respawn,
}

/// A marker writer that missed its deadline and may still be running.
type Writer = JoinHandle<io::Result<Published>>;

/// Logs one worker phase at its end.
fn phase(name: &str) {
    tracing::info!(target: "gobby.daemon", "stop phase {name}");
}

impl BackendSupervisor {
    /// The supervisor whose stop driver publishes each marker through `publish`.
    pub fn with_marker_publish(mut self, publish: Arc<dyn MarkerPublish>) -> Self {
        self.marker_publish = publish;
        self
    }

    /// The supervisor whose W2 SIGTERM fails with `errno`.
    #[cfg(test)]
    pub(crate) fn with_failing_sigterm(mut self, errno: i32) -> Self {
        self.sigterm_error = Some(errno);
        self
    }

    /// The supervisor whose stops wait `wait` for the worker after SIGTERM, in place of
    /// `budget::WORKER_WAIT`, so a test can run the deadline in real time. It replaces the stop
    /// control, so it comes before any `stop_control` call.
    #[cfg(test)]
    pub(crate) fn with_worker_wait(mut self, wait: Duration) -> Self {
        let (stop, requests) = crate::lifecycle::stop::control::StopControl::waiting(wait);
        self.stop = stop;
        self.stop_requests = tokio::sync::Mutex::new(requests);
        self
    }

    /// Runs the committed `stop` against the attached worker, W0 to W5.
    pub(super) async fn stop_worker(
        &self,
        stop: CommittedStop,
        requests: &mut StopRequests,
        backend: &mut BackendChild,
        markers: &mut IntentMarker,
        pulse: &mut Pulse<'_>,
    ) -> Result<StopEnd> {
        let driver_start = Instant::now();
        let CommittedStop {
            request,
            budget,
            stop_id,
        } = stop;
        // W0: `begin` fenced the generation; its exchange driver drains through W2 and W3.
        let exchange = self.take_for_stop();
        let generation = exchange.as_ref().map(ExchangeDriver::generation);
        phase("admission_closed");
        // W1: an HTTP stop's marker, bounded by its deadline.
        let late = match &request.marker {
            Some(spec) => {
                self.write_marker(spec, budget, stop_id, driver_start, pulse)
                    .await
            }
            None => None,
        };
        phase("marker_written");
        // W2: SIGTERM whatever the write's outcome, without waiting for the exchange.
        let signalled = self.sigterm(backend)?;
        let sigterm_at = Instant::now();
        let pending = request.marker.is_some() && self.close_marker_slot(stop_id, pulse).await;
        let worker_deadline = budget.worker_deadline(sigterm_at);
        let reap_end = budget.reap_end(sigterm_at);
        {
            // The exchange drains beside W2 and W3, so a reply in flight reaches its caller,
            // and it is dropped once the worker is reaped.
            let mut drain = pin!(async move {
                if let Some(exchange) = exchange {
                    exchange.drain_by(worker_deadline).await;
                }
                std::future::pending::<Infallible>().await
            });
            let ended = end_worker(backend, signalled, worker_deadline, reap_end);
            pulse
                .through(None, async {
                    tokio::select! { biased;
                        ended = ended => ended,
                        never = &mut drain => match never {},
                    }
                })
                .await?;
        }
        // The worker is reaped: no caller reaches its generation any more.
        self.wait.send_replace(None);
        if let Some(driver) = self.recovery_driver() {
            driver.note_child_exited(&**shared());
        }
        if let Some(generation) = generation {
            self.end_taken_generation(generation);
        }
        self.state.send_replace(BackendStatus::Stopped);
        phase("handoff_released");
        // W5: a writer still inside its renames at reap_end never respawns, so a late rename
        // cannot reach a later generation.
        if pending {
            let finished = match late {
                Some(writer) => pulse
                    .through(None, timeout_at(reap_end, writer))
                    .await
                    .is_ok(),
                None => true,
            };
            if !finished {
                tracing::warn!(target: "gobby.daemon", "stop marker still pending; not respawning");
                return Ok(StopEnd::Exit(SupervisorExit::Stopped));
            }
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
        let read = pulse.through(None, markers.after_exit(now)).await?;
        phase("marker_read");
        Ok(stop_end(&request, read, requests))
    }

    /// A committed stop with no worker alive (a crash backoff, a childless lifetime): W1's
    /// marker under the same deadline and slot protocol, then the committed intent. None for a
    /// restart whose marker is not pending; the caller decides whether a next spawn follows,
    /// and only then finishes the generation.
    pub(super) async fn stop_without_worker(
        &self,
        stop: CommittedStop,
        pulse: &mut Pulse<'_>,
    ) -> Option<SupervisorExit> {
        let driver_start = Instant::now();
        let CommittedStop {
            request,
            budget,
            stop_id,
        } = stop;
        let mut pending = false;
        if let Some(spec) = &request.marker {
            // A writer that missed its deadline is left to finish or find the slot closed.
            drop(
                self.write_marker(spec, budget, stop_id, driver_start, pulse)
                    .await,
            );
            pending = self.close_marker_slot(stop_id, pulse).await;
        }
        match request.intent {
            StopIntent::Restart if !pending => None,
            StopIntent::Stop if request.drain_terminals => Some(SupervisorExit::StopTerminals),
            _ => Some(SupervisorExit::Stopped),
        }
    }

    /// W2's SIGTERM to the worker's group, or a test's injected failure.
    fn sigterm(&self, backend: &mut BackendChild) -> io::Result<bool> {
        #[cfg(test)]
        if let Some(errno) = self.sigterm_error {
            return Err(io::Error::from_raw_os_error(errno));
        }
        backend.signal_owned_group(libc::SIGTERM)
    }

    /// The interim Rust-mode signal path: reserves a stop where the signal is seen and commits
    /// it with no marker. A stop another caller reserved is that caller's: this waits for its
    /// commit, or for its release and then reserves again.
    pub(super) async fn signal_stop(&self, requests: &mut StopRequests) -> CommittedStop {
        loop {
            if let Some(stop) = requests.try_recv() {
                return stop;
            }
            match self.stop.begin(Instant::now()) {
                // The supervisor holds the receiver and the reservation is the only one, so the
                // send succeeds and the next pass receives it.
                Ok(reservation) => drop(reservation.hand_off(StopRequest {
                    intent: StopIntent::Stop,
                    drain_terminals: false,
                    source: "signal",
                    marker: None,
                })),
                Err(_) => {
                    let mut started = self.stop.started();
                    tokio::select! { biased;
                        Some(stop) = requests.recv() => return stop,
                        _ = started.wait_for(|started| !*started) => {}
                    }
                }
            }
        }
    }

    /// W1: opens the slot for `stop_id` and runs the binding in a blocking task under the
    /// marker deadline. Returns the writer when it missed the deadline.
    async fn write_marker(
        &self,
        spec: &MarkerSpec,
        budget: StopBudget,
        stop_id: u64,
        driver_start: Instant,
        pulse: &mut Pulse<'_>,
    ) -> Option<Writer> {
        let slot = Arc::clone(self.stop.marker_slot());
        // Opened before the writer can run, so the close after the deadline always follows it.
        // Only a writer inside its renames holds this lock, and its stop never respawns.
        open_slot(&slot, stop_id);
        let publish = Arc::clone(&self.marker_publish);
        let home = self.config.home.clone();
        let (source, intent, details) = (spec.source, spec.intent, spec.details.clone());
        let mut writer = tokio::task::spawn_blocking(move || {
            publish.publish(&home, &slot, stop_id, source, intent, Some(details))
        });
        let deadline = budget.marker_deadline(driver_start);
        let failure = match pulse.through(None, timeout_at(deadline, &mut writer)).await {
            Ok(Ok(Ok(Published::Renamed))) => return None,
            Ok(Ok(Ok(Published::SlotClosed))) => "the slot closed before the rename".to_owned(),
            Ok(Ok(Err(error))) => error.to_string(),
            Ok(Err(error)) => error.to_string(),
            Err(_) => {
                tracing::warn!(
                    target: "gobby.daemon",
                    "stop marker not written: the write missed its {MARKER_IO:?} bound"
                );
                return Some(writer);
            }
        };
        tracing::warn!(target: "gobby.daemon", "stop marker not written: {failure}");
        None
    }

    /// Closes the marker slot, so a writer still running publishes nothing. Returns whether
    /// the close missed its bound, with the writer still inside its renames.
    async fn close_marker_slot(&self, stop_id: u64, pulse: &mut Pulse<'_>) -> bool {
        let slot = Arc::clone(self.stop.marker_slot());
        let close = tokio::task::spawn_blocking(move || close_slot(&slot, stop_id));
        if pulse
            .through(None, timeout(SLOT_CLOSE, close))
            .await
            .is_ok()
        {
            return false;
        }
        tracing::warn!(target: "gobby.daemon", "stop marker pending: file system stalled");
        true
    }
}

/// W2 and W3: the drain's wait for the leader up to `deadline`, then its sweep of the group and
/// the reap by `reap_end`.
async fn end_worker(
    backend: &mut BackendChild,
    signalled: bool,
    deadline: Instant,
    reap_end: Instant,
) -> Result<()> {
    backend.await_leader(signalled, deadline).await?;
    phase("worker_terminated");
    backend.sweep_and_reap(reap_end).await?;
    phase("worker_reaped");
    Ok(())
}

/// W5's outcome. An HTTP stop follows its committed intent; a signal stop follows the marker
/// read at exit, where a restart marker stops too (J13a). A restart finishes its generation, so
/// admission reopens for the next one.
fn stop_end(request: &StopRequest, read: Option<Intent>, requests: &mut StopRequests) -> StopEnd {
    let terminals = matches!(read, Some(Intent::StopTerminals | Intent::RestartTerminals));
    if request.marker.is_none() {
        return StopEnd::Exit(if terminals {
            SupervisorExit::StopTerminals
        } else {
            SupervisorExit::Stopped
        });
    }
    let restart_read = matches!(read, Some(Intent::Restart | Intent::RestartTerminals));
    if read.is_some() && restart_read != (request.intent == StopIntent::Restart) {
        tracing::warn!(
            target: "gobby.daemon",
            "stop marker at exit reads {read:?}; the committed {:?} stands",
            request.intent
        );
    }
    match request.intent {
        StopIntent::Restart => {
            requests.finish_generation();
            StopEnd::Respawn
        }
        StopIntent::Stop if request.drain_terminals => StopEnd::Exit(SupervisorExit::StopTerminals),
        StopIntent::Stop => StopEnd::Exit(SupervisorExit::Stopped),
    }
}
