//! The Rust-mode stop driver: one committed stop's worker phases, W0 to W5, run inside the
//! supervise loop's stop arm, and the same stop with no worker alive.
//!
//! W0 takes the fenced generation's exchange driver. W1 writes an HTTP stop's marker under its
//! deadline and the marker slot, and a signal stop writes none. W2 sends SIGTERM whatever the
//! write's outcome and waits for the leader up to the worker deadline, while the exchange drains
//! beside it, so a call in flight still gets the worker's reply. A committed stop or a Retire
//! closes interaction finalization admission at W0. At the leader's observed exit, admission
//! retirement waits for outstanding commits while W3 sweeps and reaps on its own deadline.
//! A leader killed at the worker deadline retires admission after its reap.
//! W4 releases a restart's handoff guard and parks a stop's guard for lease teardown.
//! W5 reads the marker as the base loop does; an HTTP stop then follows its committed intent, a
//! signal stop the marker read at exit.
//!
//! A Retire for the attached generation takes the same reservation, so an HTTP stop racing it
//! is busy. It runs W2 and W3 from SIGTERM, releases after the reap, and leaves W5 to the
//! supervise loop's exit path.

use std::time::{Duration, SystemTime, UNIX_EPOCH};
#[cfg(unix)]
use std::{future::Future, os::unix::process::ExitStatusExt as _, pin::Pin, process::ExitStatus};
use std::{io, path::Path, sync::Arc};

use anyhow::Result;
use serde_json::{Map, Value};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout, timeout_at};

#[cfg(unix)]
use super::{BackendChild, BackendStatus};
use super::{BackendSupervisor, SupervisorExit, monitor::Pulse};
#[cfg(unix)]
use crate::admin_lifecycle::handlers::RestartTicket;
use crate::admin_lifecycle::ports::{HandoffGuard, Notice, NoticePort};
#[cfg(unix)]
use crate::lifecycle::shutdown_intent::{Intent, IntentMarker};
use crate::lifecycle::shutdown_intent::{
    MarkerIntent, MarkerSlot, Published, close_slot, open_slot, publish_intent,
};
#[cfg(unix)]
use crate::lifecycle::stop::budget::TEARDOWN_END;
use crate::lifecycle::stop::budget::{MARKER_IO, NOTICE, StopBudget, T3_GUARD};
use crate::lifecycle::stop::control::{
    CommittedStop, MarkerSpec, StopIntent, StopRequest, StopRequests,
};
#[cfg(unix)]
use crate::lifecycle::stop::phase;
#[cfg(unix)]
use crate::lifecycle::worker_exchange::ExchangeDriver;
#[cfg(unix)]
use crate::startup::progress::shared;

/// How long a stop with no worker waits for a writer its close found inside its renames. One
/// still there after it is on a stalled file system, and its stop never respawns.
const SLOT_SETTLE: Duration = Duration::from_millis(50);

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
#[cfg(unix)]
pub(super) enum StopEnd {
    /// The supervisor exits.
    Exit(SupervisorExit),
    /// A restart finished its generation; the next worker spawns.
    Respawn,
}

/// How a current Retire ends the attached generation.
#[cfg(unix)]
pub(super) enum RetireEnd {
    /// The Retire's drain reaped the worker; the exit path reads the marker as after any exit,
    /// and warns when the one it applies was written after the SIGTERM at `sigterm_wall`.
    Reaped {
        status: ExitStatus,
        sigterm_wall: f64,
    },
    /// A stop held the reservation, and its driver ended the worker.
    Stop(StopEnd),
}

/// A marker writer that missed its deadline and may still be running.
type Writer = JoinHandle<io::Result<Published>>;

impl BackendSupervisor {
    /// The supervisor whose stop driver publishes each marker through `publish`.
    pub fn with_marker_publish(mut self, publish: Arc<dyn MarkerPublish>) -> Self {
        self.marker_publish = publish;
        self
    }

    /// The supervisor whose restart with no worker alive sends HOLD through `notices`, the
    /// admin ports' own binding.
    pub fn with_notices(mut self, notices: Arc<dyn NoticePort>) -> Self {
        self.notices = Some(notices);
        self
    }

    /// The notices a restart with no worker alive sends HOLD through.
    #[cfg(test)]
    pub(crate) fn notices(&self) -> Option<&Arc<dyn NoticePort>> {
        self.notices.as_ref()
    }

    /// The supervisor whose W2 SIGTERM fails with `errno`.
    #[cfg(all(test, unix))]
    pub(crate) fn with_failing_sigterm(mut self, errno: i32) -> Self {
        self.sigterm_error = Some(errno);
        self
    }

    /// The supervisor whose stops wait `wait` for the worker after SIGTERM, in place of
    /// `budget::WORKER_WAIT`, so a test can run the deadline in real time. It replaces the stop
    /// control, so it comes before any `stop_control` call.
    #[cfg(all(test, unix))]
    pub(crate) fn with_worker_wait(mut self, wait: Duration) -> Self {
        let (stop, requests) = crate::lifecycle::stop::control::StopControl::waiting(wait);
        self.stop = stop;
        self.stop_requests = tokio::sync::Mutex::new(requests);
        self
    }

    /// Runs the committed `stop` against the attached worker, W0 to W5.
    #[cfg(unix)]
    pub(super) async fn stop_worker(
        &self,
        stop: CommittedStop,
        requests: &mut StopRequests,
        backend: &mut BackendChild,
        markers: &mut IntentMarker,
        pulse: &mut Pulse<'_>,
        in_flight: Option<InFlight<'_>>,
    ) -> Result<StopEnd> {
        if stop.request.intent != StopIntent::Stop {
            return self
                .stop_worker_and_exchange(stop, requests, backend, markers, pulse, in_flight)
                .await;
        }
        let mut serving = std::pin::pin!(self.retire_serving_runtimes(Some(stop.budget), false));
        let result = {
            let mut worker = std::pin::pin!(
                self.stop_worker_and_exchange(stop, requests, backend, markers, pulse, in_flight)
            );
            tokio::select! {
                biased;
                () = &mut serving => return worker.await,
                result = &mut worker => result,
            }
        };
        pulse.through(None, serving).await;
        result
    }

    #[cfg(unix)]
    async fn stop_worker_and_exchange(
        &self,
        stop: CommittedStop,
        requests: &mut StopRequests,
        backend: &mut BackendChild,
        markers: &mut IntentMarker,
        pulse: &mut Pulse<'_>,
        in_flight: Option<InFlight<'_>>,
    ) -> Result<StopEnd> {
        if let Some(driver) = self.recovery_driver() {
            driver.commit_stop();
        }
        let driver_start = Instant::now();
        let CommittedStop {
            request,
            budget,
            stop_id,
            ticket,
            handoff_guard,
            ..
        } = stop;
        // W0: `begin` fenced the generation; its exchange driver drains through W2 and W3.
        if let Some(driver) = self.recovery_driver() {
            driver.close_interaction_finalization();
        }
        let exchange = self.take_for_stop();
        let generation = exchange.as_ref().map(ExchangeDriver::generation);
        // A Stop always exits, so its periodic work is cut from here, before the marker write.
        if request.intent == StopIntent::Stop {
            self.begin_periodic_cut(&budget);
        }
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
        let pid = backend.child.id();
        let signalled = self.sigterm(backend);
        let sigterm_at = Instant::now();
        // The slot closes before a failed SIGTERM ends the stop, so no late writer renames
        // after it.
        let pending = request.marker.is_some() && self.close_marker_slot(stop_id);
        let reap_end = budget.reap_end(sigterm_at);
        let reaped = match signalled {
            Ok(signalled) => {
                let sigterm = Sigterm {
                    signalled,
                    at: sigterm_at,
                };
                drain_from_sigterm(
                    backend,
                    exchange,
                    in_flight,
                    sigterm,
                    budget,
                    pulse,
                    async || {
                        #[cfg(test)]
                        if let Some(entered) = &self.shutdown_retirement_entered {
                            entered.notify_one();
                        }
                        self.close_admission_at_exit(budget.teardown).await;
                    },
                )
                .await
            }
            Err(error) => Err(error.into()),
        };
        let outcome = match reaped {
            Ok(outcome) => outcome,
            Err(error) => {
                // Teardown follows a failed reap. Keep the fence through its lease release.
                if let Some(guard) = handoff_guard {
                    self.stop.park_handoff_guard(guard);
                }
                return Err(error);
            }
        };
        tracing::info!(
            target: "gobby.lifecycle",
            pid,
            generation = backend.worker_generation(),
            code = ?outcome.status.code(),
            signal = ?outcome.status.signal(),
            leader_killed = outcome.leader_killed,
            "stop drain: worker drained"
        );
        self.report_drain(outcome);
        // The worker is reaped: no caller reaches its generation any more.
        self.wait.send_replace(None);
        // Admission closed at the exit. A readiness reply already in flight from an interrupted
        // start can mark the recovery row ready during the drain, so it goes back to pending.
        pulse
            .through(None, self.close_admission_at_exit(budget.teardown))
            .await;
        self.worker_reaped();
        if let Some(generation) = generation {
            self.end_taken_generation(generation);
        }
        self.state.send_replace(BackendStatus::Stopped);
        pulse
            .through(
                None,
                self.finish_handoff_guard(request.intent, handoff_guard, budget),
            )
            .await;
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
                return Ok(StopEnd::Exit(stopped(&request)));
            }
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
        let read = pulse.through(None, markers.after_exit(now)).await?;
        phase("marker_read");
        Ok(stop_end(&request, read, requests, ticket))
    }

    /// A committed stop with no worker alive (a crash backoff, a childless lifetime): a
    /// restart's HOLD first, then W1's marker under the same deadline and slot protocol, then the
    /// committed intent. None for a restart whose marker is not pending; the caller decides
    /// whether a next spawn follows, and only then finishes the generation.
    pub(super) async fn stop_without_worker(
        &self,
        stop: CommittedStop,
        pulse: &mut Pulse<'_>,
    ) -> Option<SupervisorExit> {
        if stop.request.intent != StopIntent::Stop {
            return self.stop_without_worker_inner(stop, pulse).await;
        }
        let mut serving = std::pin::pin!(self.retire_serving_runtimes(Some(stop.budget), false));
        let result = {
            let mut worker = std::pin::pin!(self.stop_without_worker_inner(stop, pulse));
            tokio::select! {
                biased;
                () = &mut serving => return worker.await,
                result = &mut worker => result,
            }
        };
        pulse.through(result, serving).await;
        result
    }

    async fn stop_without_worker_inner(
        &self,
        stop: CommittedStop,
        pulse: &mut Pulse<'_>,
    ) -> Option<SupervisorExit> {
        if let Some(driver) = self.recovery_driver() {
            driver.commit_stop();
        }
        let CommittedStop {
            request,
            budget,
            stop_id,
            handoff_guard,
            ..
        } = stop;
        // No worker sends HOLD here, so the driver does, before any marker or teardown work.
        // The marker's own bound starts once HOLD returns.
        if request.intent == StopIntent::Restart
            && let Some(notices) = &self.notices
        {
            let deadline = (Instant::now() + NOTICE).min(budget.teardown);
            let hold = timeout_at(deadline, notices.send(Notice::Hold, deadline));
            if pulse.through(None, hold).await.is_err() {
                tracing::warn!(target: "gobby.daemon", "HOLD notice cut at its bound");
            }
        }
        let driver_start = Instant::now();
        // The lease's native groups outlive a crashed worker, so a Stop cuts them here too.
        if request.intent == StopIntent::Stop {
            self.begin_periodic_cut(&budget);
        }
        let mut pending = false;
        if let Some(spec) = &request.marker {
            let late = self
                .write_marker(spec, budget, stop_id, driver_start, pulse)
                .await;
            pending = self.close_marker_slot(stop_id);
            // A writer inside its renames at the close gets SLOT_SETTLE to finish them; only one
            // still there after it is stalled. Past the bound it is left to finish.
            if pending && let Some(writer) = late {
                pending = pulse
                    .through(None, timeout(SLOT_SETTLE, writer))
                    .await
                    .is_err();
            }
            if pending {
                tracing::warn!(target: "gobby.daemon", "stop marker pending: file system stalled");
            }
        }
        pulse
            .through(
                None,
                self.finish_handoff_guard(request.intent, handoff_guard, budget),
            )
            .await;
        match request.intent {
            StopIntent::Restart if !pending => None,
            _ => Some(stopped(&request)),
        }
    }

    /// [`Self::stop_without_worker`] where no spawn can follow: a restart asks for the process to
    /// re-execute. The reservation stays held, so no later stop is admitted to an exiting
    /// supervisor.
    pub(super) async fn end_without_worker(
        &self,
        stop: CommittedStop,
        pulse: &mut Pulse<'_>,
    ) -> SupervisorExit {
        let exit = stopped(&stop.request);
        if self.stop_without_worker(stop, pulse).await.is_none() {
            self.stop.request_reexec();
        }
        exit
    }

    async fn finish_handoff_guard(
        &self,
        intent: StopIntent,
        guard: Option<HandoffGuard>,
        budget: StopBudget,
    ) {
        if let Some(guard) = guard {
            match intent {
                StopIntent::Restart => {
                    release_handoff_guard(guard, (Instant::now() + T3_GUARD).min(budget.teardown))
                        .await;
                }
                StopIntent::Stop => self.stop.park_handoff_guard(guard),
            }
        }
    }

    pub(super) async fn release_parked_handoff_guard(&self) {
        if let Some(guard) = self.stop.take_handoff_guard() {
            let deadline = Instant::now() + T3_GUARD;
            let deadline = self
                .stop
                .exit_intent()
                .borrow()
                .map_or(deadline, |budget| deadline.min(budget.teardown));
            release_handoff_guard(guard, deadline).await;
        }
        self.teardown_phase("handoff_released");
    }

    /// W2's SIGTERM to the worker's group, or a test's injected failure.
    #[cfg(unix)]
    fn sigterm(&self, backend: &mut BackendChild) -> io::Result<bool> {
        #[cfg(test)]
        if let Some(errno) = self.sigterm_error {
            return Err(io::Error::from_raw_os_error(errno));
        }
        backend.signal_owned_group(libc::SIGTERM)
    }

    #[cfg(unix)]
    pub(super) async fn drain_after_lease_loss(
        &self,
        backend: &mut BackendChild,
        in_flight: Option<InFlight<'_>>,
        pulse: &mut Pulse<'_>,
    ) -> Result<SupervisorExit> {
        self.fence_lost_chat();
        let ((), result) = tokio::join!(
            self.retire_serving_chat(None, true),
            self.drain_worker_after_lease_loss(backend, in_flight, pulse),
        );
        result
    }

    #[cfg(unix)]
    async fn drain_worker_after_lease_loss(
        &self,
        backend: &mut BackendChild,
        in_flight: Option<InFlight<'_>>,
        pulse: &mut Pulse<'_>,
    ) -> Result<SupervisorExit> {
        if let Some(driver) = self.recovery_driver() {
            pulse
                .through(
                    None,
                    driver.reset_admission_after_commits(Instant::now() + TEARDOWN_END),
                )
                .await;
        }
        self.stop_generation_frames();
        self.drain_uncommitted_worker(backend, in_flight, pulse)
            .await?;
        self.worker_reaped();
        self.state.send_replace(BackendStatus::Stopped);
        Ok(SupervisorExit::LeaseLost)
    }

    /// A lost lease or aborted start has no stop request or marker to apply.
    #[cfg(unix)]
    pub(super) async fn drain_uncommitted_worker(
        &self,
        backend: &mut BackendChild,
        in_flight: Option<InFlight<'_>>,
        pulse: &mut Pulse<'_>,
    ) -> Result<()> {
        let signalled = self.sigterm(backend)?;
        let sigterm_at = Instant::now();
        let budget = StopBudget::starting(sigterm_at);
        let exchange = self.take_for_stop();
        let generation = exchange.as_ref().map(ExchangeDriver::generation);
        let sigterm = Sigterm {
            signalled,
            at: sigterm_at,
        };
        // The callers reset admission before this drain.
        let result = drain_from_sigterm(
            backend,
            exchange,
            in_flight,
            sigterm,
            budget,
            pulse,
            async || {},
        )
        .await;
        if let Some(generation) = generation {
            self.end_taken_generation(generation);
        }
        self.report_drain(result?);
        Ok(())
    }

    /// Closes admission for the exited worker and returns its recovery row to pending.
    #[cfg(unix)]
    async fn close_admission_at_exit(&self, deadline: Instant) {
        if let Some(driver) = self.recovery_driver() {
            driver
                .note_child_exited_after_commits(&**shared(), deadline)
                .await;
        }
    }

    #[cfg(unix)]
    fn report_drain(&self, outcome: DrainOutcome) {
        tracing::debug!(target: "gobby.daemon", in_flight = ?outcome.in_flight, "worker stop drain complete");
        #[cfg(test)]
        self.last_drain.send_replace(Some(outcome));
    }

    /// A signal's stop where the supervisor sees the signal. The signal task committed it at
    /// the signal's arrival unless another caller held the reservation; that stop is the
    /// caller's, and this waits for its commit, or for its release and then commits the
    /// signal's own.
    pub(super) async fn signal_stop(&self, requests: &mut StopRequests) -> CommittedStop {
        loop {
            if let Some(stop) = requests.try_recv() {
                return stop;
            }
            // The supervisor holds the receiver, so a commit that reserved is received here.
            self.stop.commit_signal(Instant::now());
            if let Some(stop) = requests.try_recv() {
                return stop;
            }
            if let Some(stop) = self.reserved_stop(requests).await {
                return stop;
            }
        }
    }

    /// A current Retire's drain through the stop reservation (P9.3): SIGTERM at once, the kill
    /// at the worker deadline, and the release after the reap. A stop that holds the
    /// reservation ends the worker through its own driver instead.
    #[cfg(unix)]
    pub(super) async fn retire_worker(
        &self,
        requests: &mut StopRequests,
        backend: &mut BackendChild,
        markers: &mut IntentMarker,
        pulse: &mut Pulse<'_>,
    ) -> Result<RetireEnd> {
        // Only this loop takes the attached generation, so the Retire stays current across
        // the wait for a released reservation.
        let reservation = loop {
            match self.stop.begin(Instant::now()) {
                Ok(reservation) => break reservation,
                Err(_) => {
                    tracing::info!(
                        target: "gobby.daemon",
                        "retire deferred: a stop holds the reservation"
                    );
                    if let Some(stop) = pulse.through(None, self.reserved_stop(requests)).await {
                        let ended = self.stop_worker(stop, requests, backend, markers, pulse, None);
                        return Ok(RetireEnd::Stop(ended.await?));
                    }
                }
            }
        };
        // W0: `begin` fenced the generation; its exchange drains from SIGTERM.
        if let Some(driver) = self.recovery_driver() {
            driver.close_interaction_finalization();
        }
        let exchange = self.take_for_stop();
        let generation = exchange.as_ref().map(ExchangeDriver::generation);
        let signalled = self.sigterm(backend)?;
        let sigterm_at = Instant::now();
        let sigterm_wall = wall_seconds()?;
        let budget = reservation.budget();
        let sigterm = Sigterm {
            signalled,
            at: sigterm_at,
        };
        let status = drain_from_sigterm(
            backend,
            exchange,
            None,
            sigterm,
            budget,
            pulse,
            async || {
                self.close_admission_at_exit(budget.teardown).await;
            },
        )
        .await?
        .status;
        // The release lifts the registered flag, so the reaped generation ends first (P9.2).
        if let Some(generation) = generation {
            self.end_taken_generation(generation);
        }
        drop(reservation);
        Ok(RetireEnd::Reaped {
            status,
            sigterm_wall,
        })
    }

    /// After `begin` found a stop reserved: that stop once committed, or None once it is
    /// released. `wait_for` reads the watch first, so a release before its first poll is seen.
    async fn reserved_stop(&self, requests: &mut StopRequests) -> Option<CommittedStop> {
        let mut started = self.stop.started();
        tokio::select! { biased;
            Some(stop) = requests.recv() => Some(stop),
            _ = started.wait_for(|started| !*started) => None,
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
        // The writer holds the machine claim until it returns, so no replacement on this home
        // starts under its rename, even when the owner is cut first. A closure the runtime
        // drops unstarted wrote nothing and frees its clone.
        let claim = self.pid_claim.clone();
        let mut writer = tokio::task::spawn_blocking(move || {
            let published = publish.publish(&home, &slot, stop_id, source, intent, Some(details));
            drop(claim);
            published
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

    /// Closes the marker slot at once, so a writer still running publishes nothing. Returns
    /// whether this stop's writer was already inside its renames (pending): the caller settles
    /// it under its own bound before a pending writer suppresses a respawn.
    fn close_marker_slot(&self, stop_id: u64) -> bool {
        close_slot(self.stop.marker_slot(), stop_id)
    }

    /// Releases the machine claim at the end of a lifetime. A marker writer still running holds
    /// its own clone, so the flock stays until that writer returns or the process exits, and no
    /// replacement on this home starts under a late rename.
    pub(super) fn release_machine_claim(&mut self) {
        if let Some(claim) = self.pid_claim.take()
            && Arc::try_unwrap(claim).is_err()
        {
            tracing::warn!(
                target: "gobby.daemon",
                "stop marker still pending; keeping the machine claim until it finishes"
            );
        }
    }
}

async fn release_handoff_guard(guard: HandoffGuard, deadline: Instant) {
    if !matches!(
        timeout_at(deadline, guard.release(deadline)).await,
        Ok(Ok(()))
    ) {
        tracing::warn!(target: "gobby.daemon", "handoff guard lost before release");
    }
}

/// The wall-clock second now, as markers stamp it.
#[cfg(unix)]
fn wall_seconds() -> Result<f64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64())
}

/// A startup exchange retains its transport while the supervisor drains the worker.
#[cfg(unix)]
pub(super) type InFlight<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(unix)]
pub(super) enum FlightDisposition {
    Moved,
    None,
}

#[derive(Clone, Copy, Debug)]
#[cfg(unix)]
pub(super) struct DrainOutcome {
    pub(super) status: ExitStatus,
    pub(super) in_flight: FlightDisposition,
    leader_killed: bool,
}

/// W2's SIGTERM: whether it reached the worker's group, and when it was sent.
#[derive(Clone, Copy)]
#[cfg(unix)]
struct Sigterm {
    signalled: bool,
    at: Instant,
}

/// Keep the fenced transport open through the leader's shutdown and reap. An attached exchange
/// driver runs throughout and joins by `reap_end`. Startup polling ends when the drain reaps it.
/// `on_exit` runs as [`end_worker`] says.
#[cfg(unix)]
async fn drain_from_sigterm(
    backend: &mut BackendChild,
    exchange: Option<ExchangeDriver>,
    in_flight: Option<InFlight<'_>>,
    sigterm: Sigterm,
    budget: StopBudget,
    pulse: &mut Pulse<'_>,
    on_exit: impl AsyncFnOnce(),
) -> Result<DrainOutcome> {
    let Sigterm { signalled, at } = sigterm;
    let worker_deadline = budget.worker_deadline(at);
    let reap_end = budget.reap_end(at);
    let (terminated, on_terminated) = tokio::sync::oneshot::channel();
    let drain = async move {
        // A wait that failed drops the sender, which ends this wait too.
        let _ = on_terminated.await;
        if let Some(exchange) = exchange {
            exchange.drain_by(worker_deadline).await;
        }
    };
    let ended = end_worker(
        backend,
        signalled,
        worker_deadline,
        reap_end,
        terminated,
        on_exit,
    );
    pulse
        .through(None, async {
            let reaped = async { tokio::join!(ended, drain).0 };
            let (drained, in_flight) = if let Some(mut flight) = in_flight {
                tokio::pin!(reaped);
                let status = tokio::select! { biased;
                    () = &mut flight => reaped.await,
                    status = &mut reaped => status,
                };
                (status?, FlightDisposition::Moved)
            } else {
                (reaped.await?, FlightDisposition::None)
            };
            Ok(DrainOutcome {
                status: drained.status,
                in_flight,
                leader_killed: drained.leader_killed,
            })
        })
        .await
}

/// W2 and W3: the drain's wait for the leader up to `deadline`, then the reap by `reap_end`. A
/// leader that exited gives its group the bounded wait before survivors are killed; a leader
/// alive at the deadline is killed with its group at once. `terminated` is sent once the wait
/// ends. `on_exit` runs at a leader's observed exit, before the group wait, or after the reap of
/// a leader killed at the deadline.
#[cfg(unix)]
pub(super) async fn end_worker(
    backend: &mut BackendChild,
    signalled: bool,
    deadline: Instant,
    reap_end: Instant,
    terminated: tokio::sync::oneshot::Sender<()>,
    on_exit: impl AsyncFnOnce(),
) -> Result<super::child::Drained> {
    let exited = backend.await_leader(signalled, deadline).await?;
    let _ = terminated.send(());
    let status = if exited {
        // Admission waits for a finalizing interaction while the worker group reaps on its
        // original deadline. The surrounding pulse keeps the lease heartbeat live.
        let closed = async {
            on_exit().await;
            phase("worker_terminated");
        };
        let ((), status) = tokio::join!(closed, backend.wait_sweep_and_reap(deadline, reap_end));
        status?
    } else {
        phase("worker_terminated");
        let status = backend.sweep_and_reap(reap_end).await?;
        on_exit().await;
        status
    };
    phase("worker_reaped");
    Ok(super::child::Drained {
        status,
        leader_killed: !exited,
    })
}

/// W5's outcome. An HTTP stop follows its committed intent; a signal stop follows the marker
/// read at exit, where a restart marker stops too (J13a). A restart finishes its generation, so
/// admission reopens for the next one.
#[cfg(unix)]
fn stop_end(
    request: &StopRequest,
    read: Option<Intent>,
    requests: &mut StopRequests,
    ticket: Option<RestartTicket>,
) -> StopEnd {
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
            drop(ticket);
            requests.finish_generation();
            StopEnd::Respawn
        }
        StopIntent::Stop => StopEnd::Exit(stopped(request)),
    }
}

/// The exit of a committed stop that does not respawn: its request's terminal drain, whatever
/// became of its marker.
fn stopped(request: &StopRequest) -> SupervisorExit {
    if request.drain_terminals {
        SupervisorExit::StopTerminals
    } else {
        SupervisorExit::Stopped
    }
}
