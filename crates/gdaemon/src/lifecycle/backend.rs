//! Native backend supervision for the runtime owner.

use super::{
    pid_file::PidFileClaim,
    shutdown_intent::{ExitReadHold, Intent, IntentMarker},
    stop::{
        budget,
        control::{StopControl, StopRequests},
    },
    worker_handshake::{GenerationSource, RUNNER_DEFAULT, RunnerMode},
};
use crate::family_start::{Disposition, disposition};
use crate::lease::{ActiveDaemonLease, LeaseLoss, NamedGuard, NamedLock};
use crate::lifecycle::recovery::driver::RecoveryDriver;
use crate::lifecycle::services::{SERVICE_START_ORDER, StartEntry};
use crate::startup::gate::{GateError, StartGate};
use crate::startup::progress::shared;
use anyhow::{Context, Result, ensure};
use gobby_core::write_fence::WriteFence;
use gobby_terminals::write_api::TokenSlot;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    io::Write as _,
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::watch,
    time::{Instant, interval_at},
};

mod child;
mod group_exit;
#[cfg(unix)]
mod handshake;
mod monitor;
mod periodic;
mod spawn;
mod stop;
mod teardown;

pub(crate) use child::BackendChild;
use child::lock_reporting;
use handshake::StartNext;
use monitor::{BetweenWorkers, Pulse};
// The unit tests reach this through `use super::*`; the moved child code imports its own.
#[cfg(test)]
use std::io;

pub use gobby_core::family::BackendStatus;
pub use monitor::HEARTBEAT_LOCK_LIMIT;
pub use stop::MarkerPublish;
use stop::{RetireEnd, StopEnd};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SupervisorExit {
    Standby,
    Stopped,
    LeaseLost,
    Refused,
    StopTerminals,
    RestartTerminals,
}

impl SupervisorExit {
    pub fn drains_terminals(self) -> bool {
        matches!(self, Self::StopTerminals | Self::RestartTerminals)
    }
}

pub struct BackendConfig {
    pub home: PathBuf,
    pub command: Vec<OsString>,
    pub environment: BTreeMap<OsString, OsString>,
    /// Handed to each backend on its own inherited pipe, never in argv or env.
    pub front_door_secret: Option<String>,
    pub drain_timeout: Duration,
    pub heartbeat_interval: Duration,
    /// Holds the running child's write token; each spawn installs a fresh one.
    pub write_token: TokenSlot,
    /// Grace a backend gets after an observed shutdown intent before it is drained.
    pub exit_grace: Duration,
    /// Cadence of the supervisor's wait reports while a backend has not exited.
    pub report_interval: Duration,
    /// Longest the supervisor waits for the lease lock at a lifetime's entry and at its release
    /// before it fails, naming the holder. A supervised heartbeat waits at most
    /// [`HEARTBEAT_LOCK_LIMIT`].
    pub lease_lock_limit: Duration,
    /// Sink for supervisor wait reports; stderr unless a caller captures them.
    pub reporter: Arc<dyn Fn(&str) + Send + Sync>,
}

impl BackendConfig {
    pub fn from_environment(home: &Path) -> Result<Self> {
        let value = match std::env::var("GOBBY_BACKEND_COMMAND") {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(error) => return Err(error).context("GOBBY_BACKEND_COMMAND must be UTF-8"),
        };
        Self::from_command_json(home, value.as_deref())
    }

    pub fn from_command_json(home: &Path, command: Option<&str>) -> Result<Self> {
        let argv: Vec<String> = match command {
            Some(value) => serde_json::from_str(value)
                .context("GOBBY_BACKEND_COMMAND must be a JSON argv array")?,
            None => vec!["python".into(), "-m".into(), "gobby.runner".into()],
        };
        ensure!(
            !argv.is_empty() && !argv[0].is_empty() && argv.iter().all(|s| !s.contains('\0')),
            "GOBBY_BACKEND_COMMAND requires a nonempty executable and no NUL bytes"
        );
        Ok(Self {
            home: home.into(),
            command: argv.into_iter().map(OsString::from).collect(),
            environment: BTreeMap::new(),
            front_door_secret: None,
            // Python runner_lifecycle_shutdown's overall settlement budget.
            drain_timeout: Duration::from_secs(17),
            heartbeat_interval: Duration::from_secs(1),
            write_token: TokenSlot::default(),
            exit_grace: Duration::from_secs(60),
            report_interval: Duration::from_secs(60),
            lease_lock_limit: Duration::from_secs(120),
            reporter: Arc::new(|line: &str| crate::logging::raw_stderr(line)),
        })
    }
}

pub struct BackendSupervisor {
    lease: Option<Arc<NamedLock<ActiveDaemonLease>>>,
    /// Publishes the lease as lost without its lock; taken at each lifetime's standby check.
    loss: Option<LeaseLoss>,
    pid_claim: Option<PidFileClaim>,
    config: BackendConfig,
    state: watch::Sender<BackendStatus>,
    /// The reason the supervisor is waiting now (a lease-lock holder or the backend's exit),
    /// or None when it is not waiting. The front door reports it beside the backend state.
    wait: watch::Sender<Option<String>>,
    /// Which runner the spawned workers serve. Only Rust mode runs the handshake.
    mode: RunnerMode,
    /// Assigns the generation of each worker session this supervisor spawns.
    generations: GenerationSource,
    /// A test's hold on the marker read after each exit; production sets none.
    exit_read_hold: Option<ExitReadHold>,
    /// False when the lifetime holds the lease and runs its services with no backend child.
    spawns: bool,
    /// The startup predecessor gate, run on the held lease before anything is admitted.
    gate: Option<Arc<dyn StartGate>>,
    /// The write fence of the lifetime admitted last; its epoch rides each worker spawn.
    fence: Option<WriteFence>,
    /// The recovery order's driver, installed by `with_recovery`. Only a Rust-mode supervisor
    /// reaches it, through `recovery_driver`.
    recovery: Option<Arc<RecoveryDriver>>,
    /// The worker start list: the compiled order unless `with_service_list` replaced it. Only a
    /// Rust-mode supervisor reaches it, through `service_list`.
    services: &'static [StartEntry],
    /// The lease's periodic and exchange drivers and the current-client watch.
    lease_work: periodic::LeaseWork,
    /// The one stop reservation the admin rows and the signals share.
    stop: StopControl,
    /// The committed stops, received by the supervise loop alone.
    stop_requests: tokio::sync::Mutex<StopRequests>,
    /// How W1 writes each HTTP stop's marker.
    marker_publish: Arc<dyn MarkerPublish>,
    /// A test's injected W2 SIGTERM failure, as this errno; production sets none.
    #[cfg(test)]
    sigterm_error: Option<i32>,
    /// The result of W2 and W3 for process timing tests.
    #[cfg(test)]
    last_drain: watch::Sender<Option<stop::DrainOutcome>>,
    /// Holds the spawn await at its return point so a request can arrive while it is pending.
    #[cfg(test)]
    spawn_hold: Option<ExitReadHold>,
    /// The first handshake's injected deadline for deterministic boundary tests.
    #[cfg(test)]
    test_readiness_deadline: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<Instant>>>,
}

impl BackendSupervisor {
    pub fn new(lease: ActiveDaemonLease, pid_claim: PidFileClaim, config: BackendConfig) -> Self {
        Self::with_lease(Some(Arc::new(NamedLock::new(lease))), pid_claim, config)
    }

    pub fn with_lease(
        lease: Option<Arc<NamedLock<ActiveDaemonLease>>>,
        pid_claim: PidFileClaim,
        config: BackendConfig,
    ) -> Self {
        Self::with_runner(lease, pid_claim, config, RUNNER_DEFAULT)
    }

    /// Builds a supervisor whose worker handshake runs for `mode`.
    pub fn with_runner(
        lease: Option<Arc<NamedLock<ActiveDaemonLease>>>,
        pid_claim: PidFileClaim,
        config: BackendConfig,
        mode: RunnerMode,
    ) -> Self {
        let (state, _) = watch::channel(BackendStatus::Standby);
        let (wait, _) = watch::channel(None);
        let (stop, stop_requests) = StopControl::new();
        Self {
            lease,
            loss: None,
            pid_claim: Some(pid_claim),
            config,
            state,
            wait,
            mode,
            generations: GenerationSource::default(),
            exit_read_hold: None,
            spawns: true,
            gate: None,
            fence: None,
            recovery: None,
            services: SERVICE_START_ORDER,
            lease_work: periodic::LeaseWork::new(),
            stop,
            stop_requests: tokio::sync::Mutex::new(stop_requests),
            marker_publish: Arc::new(stop::FsMarkerPublish),
            #[cfg(test)]
            sigterm_error: None,
            #[cfg(test)]
            last_drain: watch::channel(None).0,
            #[cfg(test)]
            spawn_hold: None,
            #[cfg(test)]
            test_readiness_deadline: std::sync::Mutex::new(None),
        }
    }

    #[cfg(test)]
    fn with_test_readiness_deadline(
        mut self,
        deadline: tokio::sync::oneshot::Receiver<Instant>,
    ) -> Self {
        self.test_readiness_deadline = std::sync::Mutex::new(Some(deadline));
        self
    }

    /// The supervisor whose lifetimes run `gate` on the held lease, after the entry heartbeat
    /// and before anything is admitted. A lifetime with no lease runs no gate.
    pub fn with_gate(mut self, gate: Arc<dyn StartGate>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Installs the recovery driver. A Python-mode supervisor never reaches it.
    pub fn with_recovery(mut self, driver: Arc<RecoveryDriver>) -> Self {
        driver.monitor_readiness.set_runner_mode(self.mode);
        self.recovery = Some(driver);
        self
    }

    /// The stop control the admin rows and the signal path reserve and commit stops through.
    pub fn stop_control(&self) -> StopControl {
        self.stop.clone()
    }

    /// Replaces the compiled worker start list with `list`. Production keeps the compiled order.
    pub fn with_service_list(mut self, list: &'static [StartEntry]) -> Self {
        self.services = list;
        self
    }

    /// The start list a spawned worker runs: none in Python mode.
    pub fn service_list(&self) -> &[StartEntry] {
        match self.mode {
            RunnerMode::Python => &[],
            RunnerMode::Rust => self.services,
        }
    }

    /// The runner mode the worker handshake runs for.
    pub fn runner_mode(&self) -> RunnerMode {
        self.mode
    }

    /// The generation source for a spawned worker: Some only in Rust mode, where each spawn
    /// draws a generation and runs the handshake. Python spawns draw none.
    fn spawn_generations(&self) -> Option<&GenerationSource> {
        match self.mode {
            RunnerMode::Python => None,
            RunnerMode::Rust => Some(&self.generations),
        }
    }

    /// Drains a child outside a stop: at a shutdown, a lease loss or a lingering announced exit.
    /// Every such drain goes through here. Rust mode waits for the leader up to 28 s from SIGTERM
    /// and always sweeps the group; Python mode keeps its whole `drain_timeout` sleep. `on_exit`
    /// runs once: at the leader's observed exit inside the Rust-mode wait, otherwise once the
    /// leader is reaped.
    async fn drain_child(
        &self,
        backend: &mut BackendChild,
        on_exit: impl FnOnce(),
    ) -> Result<child::Drained> {
        match self.mode {
            RunnerMode::Rust => backend.drain_until(budget::from_sigterm, on_exit).await,
            RunnerMode::Python => backend.drain(self.config.drain_timeout, on_exit).await,
        }
    }

    /// The installed recovery driver, in Rust mode only. Every supervisor use of the driver goes
    /// through here, so a Python-mode supervisor never reaches it.
    fn recovery_driver(&self) -> Option<&RecoveryDriver> {
        self.recovery
            .as_deref()
            .filter(|_| self.mode == RunnerMode::Rust)
    }

    /// The number of generations this supervisor has drawn for its workers.
    #[cfg(test)]
    pub(crate) fn issued_generations(&self) -> u64 {
        self.generations.issued()
    }

    pub fn subscribe(&self) -> watch::Receiver<BackendStatus> {
        self.state.subscribe()
    }

    /// Publishes a sticky refusal without running: a start failure no relaunch clears.
    pub(crate) fn refuse(&self, reason: String) {
        self.state.send_replace(BackendStatus::Refused { reason });
    }

    /// The supervisor's current wait reason, or None when it is not waiting.
    pub fn subscribe_wait(&self) -> watch::Receiver<Option<String>> {
        self.wait.subscribe()
    }

    /// Publishes a wait reason for the front door and echoes it to the configured reporter.
    fn report(&self, line: &str) {
        self.wait.send_replace(Some(line.to_owned()));
        (self.config.reporter)(line);
    }

    /// Waits for the lease lock, publishing each wait reason and clearing it once the wait ends.
    async fn lock_lease<'a>(
        &'a self,
        lease: &'a NamedLock<ActiveDaemonLease>,
        limit: Duration,
    ) -> Result<NamedGuard<'a, ActiveDaemonLease>> {
        let started = Instant::now();
        let reporter = |line: &str| {
            self.report(line);
            self.record_progress(std::process::id(), "lease lock wait", started);
        };
        let outcome = lock_reporting(lease, self.config.report_interval, limit, &reporter).await;
        if outcome.is_ok() {
            self.wait.send_replace(None);
        }
        outcome
    }

    /// Run one ownership lifetime. Refused instances never acquire or spawn again.
    /// Dropping/cancelling this future kills its child and closes the liveness writer.
    ///
    /// With a startup gate and a held lease, the gate runs after the entry heartbeat, on the
    /// lease's own session, then a second heartbeat runs before the lease's work starts. A
    /// lease lost in either is standby; a gate failure starts nothing and is the lifetime's
    /// error; a stop during the gate is a stop.
    pub async fn run(&mut self, shutdown: watch::Receiver<bool>) -> Result<SupervisorExit> {
        self.run_admitting(shutdown, async |_| Ok(())).await
    }

    /// [`Self::run`] with the lifetime's admission: `admit` starts the lease's services under
    /// the write fence the lifetime holds, once the gate and the lease recheck pass and before
    /// the lease work. A failed admission is the lifetime's error and still releases the lease.
    pub async fn run_admitting(
        &mut self,
        mut shutdown: watch::Receiver<bool>,
        admit: impl AsyncFnOnce(Option<WriteFence>) -> Result<()>,
    ) -> Result<SupervisorExit> {
        if matches!(*self.state.borrow(), BackendStatus::Refused { .. }) {
            return Ok(SupervisorExit::Refused);
        }
        if self.pid_claim.is_none() {
            return Ok(SupervisorExit::Stopped);
        }
        // A lifetime the gate ended before any lease work started: its exit, which skips the
        // supervision and the lease work's end and goes straight to the release below.
        let mut gated: Option<Result<SupervisorExit>> = None;
        let mut gate_stop = None;
        if let Some(lease) = &self.lease {
            let mut guard = self.lock_lease(lease, self.config.lease_lock_limit).await?;
            if let Err(error) = guard.heartbeat().await {
                tracing::warn!(
                    target: "gobby.lifecycle",
                    "backend lease not held at lifetime start: {error:#}"
                );
                let standby = Ok(SupervisorExit::Standby);
                if let Some(driver) = self.recovery_driver() {
                    driver.after_lifetime(&standby, &**shared());
                }
                return standby;
            }
            let loss = guard.loss();
            if let Some(gate) = self.gate.clone() {
                let mut requests = self
                    .stop_requests
                    .try_lock()
                    .context("another supervise loop holds the stop requests")?;
                // A stop drops the gate, which ends its transaction and the lease session together.
                let ran = tokio::select! { biased;
                    Some(stop) = requests.recv(), if self.mode == RunnerMode::Rust => {
                        gate_stop = Some(stop);
                        None
                    }
                    _ = shutdown_signal(&mut shutdown) => {
                        if self.mode == RunnerMode::Rust {
                            gate_stop = Some(self.signal_stop(&mut requests).await);
                        }
                        None
                    }
                    ran = gate.run(&mut guard) => Some(ran),
                };
                match ran {
                    None => gated = Some(Ok(SupervisorExit::Stopped)),
                    Some(Err(GateError::LeaseLost(reason))) => {
                        tracing::warn!(
                            target: "gobby.lifecycle",
                            "backend lease lost during the startup gate: {reason}"
                        );
                        return Ok(SupervisorExit::Standby);
                    }
                    Some(Err(GateError::Failed(reason))) => {
                        gated = Some(Err(anyhow::Error::msg(reason)));
                    }
                    Some(Ok(())) => {
                        // The lease must still be held after the gate commits, before admission.
                        if let Err(error) = guard.heartbeat().await {
                            tracing::warn!(
                                target: "gobby.lifecycle",
                                "backend lease lost after the startup gate: {error:#}"
                            );
                            return Ok(SupervisorExit::Standby);
                        }
                    }
                }
            }
            let fence = guard.write_fence();
            drop(guard);
            self.fence = fence;
            self.loss = Some(loss);
        } else {
            self.fence = None;
        }
        if gated.is_none() {
            // Either failure is the lifetime's error and still reaches the release below.
            let admitted = match admit(self.fence.clone()).await {
                Ok(()) => self.start_lease_work(),
                Err(error) => Err(error),
            };
            if let Err(error) = admitted {
                gated = Some(Err(error));
            }
        }
        let result = if let Some(result) = gated {
            if let Some(stop) = gate_stop {
                let mut pulse = Pulse::new(self);
                let exit = self.end_without_worker(stop, &mut pulse).await;
                self.settle_pulse(&mut pulse).await;
                Ok(exit)
            } else {
                result
            }
        } else {
            let mut pulse = Pulse::new(self);
            let result = self.supervise(&mut shutdown, &mut pulse).await;
            let exit = result.as_ref().ok().copied();
            // A committed stop that did not respawn cuts the periodic work under its budget,
            // before any teardown is awaited.
            self.cut_on_exit(exit);
            // Clear the worker's readiness before draining the lease's periodic and exchange work.
            if let Some(driver) = self.recovery_driver() {
                driver.note_child_exited(&**shared());
            }
            // The lease keeps its heartbeat through the end, so a loss during the end is published.
            pulse.through(exit, self.end_lease_work(exit)).await;
            // No heartbeat is left in flight past this point, on any exit.
            self.settle_pulse(&mut pulse).await;
            result
        };
        if let Some(driver) = self.recovery_driver() {
            driver.after_lifetime(&result, &**shared());
        }
        // Nothing verifies the lease from here to its release, so the watch must not read Active
        // through the release's lock wait. A terminal restart keeps the lease, and its watch.
        if !matches!(result, Ok(SupervisorExit::RestartTerminals))
            && let Some(loss) = &self.loss
        {
            loss.publish();
        }
        // release takes the dedicated connection before awaiting, so failures and
        // cancellation cannot retain the advisory lock. Keep the machine claim
        // through lease loss and sticky refusal; release it on stop or error.
        if !matches!(
            result,
            Ok(SupervisorExit::Refused
                | SupervisorExit::LeaseLost
                | SupervisorExit::RestartTerminals)
        ) {
            self.pid_claim.take();
            self.state.send_replace(BackendStatus::Stopped);
        }
        let release = match result {
            Ok(SupervisorExit::RestartTerminals) => Ok(()),
            _ => self.release_lease().await,
        };
        self.release_parked_handoff_guard().await;
        match result {
            Err(error) => {
                if let Err(release_error) = release {
                    tracing::warn!(target: "gobby.lifecycle", "lease release: {release_error:#}");
                }
                Err(error)
            }
            Ok(outcome) => {
                release?;
                Ok(outcome)
            }
        }
    }

    async fn supervise(
        &self,
        shutdown: &mut watch::Receiver<bool>,
        pulse: &mut Pulse<'_>,
    ) -> Result<SupervisorExit> {
        ensure!(
            !self.config.heartbeat_interval.is_zero(),
            "heartbeat interval must be positive"
        );
        ensure!(
            !self.config.report_interval.is_zero(),
            "report interval must be positive"
        );
        if !self.spawns {
            return self.hold_without_child(shutdown, pulse).await;
        }
        let mut markers =
            IntentMarker::new(&self.config.home).with_hold(self.exit_read_hold.clone());
        let mut retires = (self.lease_work.retires.try_lock())
            .context("another supervise loop holds the Retire channel")?;
        let mut requests = (self.stop_requests.try_lock())
            .context("another supervise loop holds the stop requests")?;
        let mut crashes = 0u32;
        'spawn: loop {
            match pulse.prove_before_spawn(shutdown, &mut requests).await {
                BetweenWorkers::Done(()) => {}
                BetweenWorkers::Respawn => {
                    crashes = 0;
                    continue;
                }
                BetweenWorkers::Exit(exit) => return Ok(exit),
            }
            markers.before_spawn().await?;
            // The round is captured before the spawn, and the row goes pending with it. The
            // pre-spawn steps and each family's `before_spawn` then run with no worker alive.
            if let Some(driver) = self.recovery_driver() {
                driver.begin_round(&**shared());
                let ran = match pulse
                    .between_workers(shutdown, &mut requests, driver.run_pre_spawn())
                    .await
                {
                    BetweenWorkers::Done(ran) => ran,
                    BetweenWorkers::Respawn => {
                        crashes = 0;
                        continue;
                    }
                    BetweenWorkers::Exit(exit) => return Ok(exit),
                };
                if let Err(failure) = ran {
                    match disposition(&failure) {
                        Disposition::Exit => {
                            // A relaunch could clear it: the crash backoff, no child this round.
                            tracing::warn!(
                                target: "gobby.lifecycle",
                                "pre-spawn recovery step failed: {}: {}",
                                failure.family,
                                failure.message
                            );
                            let delay = crash_delay(crashes);
                            crashes = crashes.saturating_add(1);
                            self.state.send_replace(BackendStatus::Backoff { delay });
                            if let Some(exit) = pulse.back_off(delay, shutdown, &mut requests).await
                            {
                                return Ok(exit);
                            }
                            continue;
                        }
                        Disposition::Refuse { reason } => {
                            tracing::warn!(
                                target: "gobby.lifecycle",
                                "pre-spawn recovery step refused the start: {reason}"
                            );
                            self.refuse(reason);
                            return Ok(SupervisorExit::Refused);
                        }
                    }
                }
            }
            // Settle any heartbeat still in flight and check for a queued stop before spawning.
            match pulse.prove_before_spawn(shutdown, &mut requests).await {
                BetweenWorkers::Done(()) => {}
                BetweenWorkers::Respawn => {
                    crashes = 0;
                    continue;
                }
                BetweenWorkers::Exit(exit) => return Ok(exit),
            }
            let epoch = self.fence.as_ref().map(WriteFence::epoch);
            let mut backend =
                BackendChild::spawn_fenced(&self.config, self.spawn_generations(), epoch).await?;
            #[cfg(test)]
            if let Some(ExitReadHold { mut held, parked }) = self.spawn_hold.clone() {
                parked.notify_one();
                let _ = held.wait_for(|held| !*held).await;
            }
            if let Some(driver) = self.recovery_driver() {
                driver.note_spawned();
            }
            let started_at = Instant::now();
            let pid = backend.child.id().context("spawned backend has no PID")?;
            self.state.send_replace(BackendStatus::Starting { pid });
            // A Rust-mode child answers its handshake before the wait loop supervises it.
            if let Some(attachment) = backend.worker.take() {
                match self
                    .supervise_handshake(
                        &mut backend,
                        attachment,
                        shutdown,
                        pulse,
                        &mut requests,
                        &mut markers,
                    )
                    .await?
                {
                    StartNext::Serving => {}
                    StartNext::Exit(exit) => return Ok(exit),
                    StartNext::Aborted => continue,
                    StartNext::Respawn => {
                        crashes = 0;
                        continue;
                    }
                    StartNext::Crash => {
                        let delay = crash_delay(crashes);
                        crashes = crashes.saturating_add(1);
                        self.state.send_replace(BackendStatus::Backoff { delay });
                        if let Some(exit) = pulse.back_off(delay, shutdown, &mut requests).await {
                            return Ok(exit);
                        }
                        continue;
                    }
                }
            }
            let mut reports = interval_at(
                Instant::now() + self.config.report_interval,
                self.config.report_interval,
            );
            reports.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first intent this backend announced, and when the supervisor first saw it.
            let mut announced: Option<(Intent, Instant)> = None;
            // The leader's exit is observed without reaping it, so its group ID stays reserved
            // while the rest of the group is ended. One wait per spawn, polled across the loop.
            let mut leader_exit = std::pin::pin!(group_exit::leader_exit(i32::try_from(pid)?));
            // Whether the exited worker's admission and generation were already ended.
            let mut fenced = false;
            // `retired_at` is the wall-clock second of a Retire's SIGTERM, when one ended it.
            let (status, reaped, retired_at): (ExitStatus, bool, Option<f64>) = loop {
                tokio::select! { biased;
                    // A committed stop runs its driver to the end inside this arm (Rust mode).
                    Some(stop) = requests.recv(), if self.mode == RunnerMode::Rust => {
                        let ended = self
                            .stop_worker(stop, &mut requests, &mut backend, &mut markers, pulse, None);
                        match ended.await? {
                            StopEnd::Exit(exit) => return Ok(exit),
                            StopEnd::Respawn => {
                                crashes = 0;
                                continue 'spawn;
                            }
                        }
                    }
                    _ = shutdown_signal(shutdown) => {
                        if self.mode == RunnerMode::Python {
                            return self.drain_for_shutdown(&mut backend, &mut markers, pulse).await;
                        }
                        // A Rust-mode signal runs the same driver, as a stop with no marker.
                        let stop = pulse.through(None, self.signal_stop(&mut requests)).await;
                        let ended = self
                            .stop_worker(stop, &mut requests, &mut backend, &mut markers, pulse, None);
                        match ended.await? {
                            StopEnd::Exit(exit) => return Ok(exit),
                            StopEnd::Respawn => {
                                crashes = 0;
                                continue 'spawn;
                            }
                        }
                    }
                    exited = &mut leader_exit => {
                        exited?;
                        fenced = true;
                        let end = self.end_exited_worker(&mut backend);
                        break (pulse.through(None, end).await?, false, None);
                    }
                    beaten = pulse.next() => {
                        if let Err(error) = beaten {
                            tracing::warn!(target: "gobby.lifecycle", "backend lease lost: {error:#}");
                            if self.mode == RunnerMode::Rust {
                                return self.drain_after_lease_loss(&mut backend, None, pulse).await;
                            }
                            self.reset_admission();
                            // The link is retired before the worker is drained.
                            self.end_generation();
                            self.drain_child(&mut backend, || {}).await?;
                            self.worker_reaped();
                            self.state.send_replace(BackendStatus::Stopped);
                            return Ok(SupervisorExit::LeaseLost);
                        }
                        if announced.is_none() {
                            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
                            if let Some(intent) = pulse.through(None, markers.pending(now)).await? {
                                announced = Some((intent, Instant::now()));
                                // The worker announced its own stop: it gets no further frame.
                                self.stop_generation_frames();
                            }
                        }
                        // A backend that announced its own exit gets the grace to leave on its
                        // own; a lingering one is drained, and its intent is then applied below.
                        if let Some((_, seen)) = announced
                            && seen.elapsed() >= self.config.exit_grace
                        {
                            fenced = true;
                            let drain =
                                self.drain_child(&mut backend, || self.fence_exited_worker());
                            break (pulse.through(None, drain).await?.status, true, None);
                        }
                    }
                    // A Retire for the attached generation drains its worker through the stop
                    // reservation, then takes the exit path below: the marker and shutdown
                    // mappings, or the crash backoff. A stale one, naming a replaced generation,
                    // changes nothing.
                    Some(retire) = retires.recv() => {
                        if self.retire_is_current(retire) {
                            let retired = self
                                .retire_worker(&mut requests, &mut backend, &mut markers, pulse);
                            match retired.await? {
                                RetireEnd::Reaped {
                                    status,
                                    sigterm_wall,
                                } => break (status, true, Some(sigterm_wall)),
                                RetireEnd::Stop(StopEnd::Exit(exit)) => return Ok(exit),
                                RetireEnd::Stop(StopEnd::Respawn) => {
                                    crashes = 0;
                                    continue 'spawn;
                                }
                            }
                        }
                    }
                    _ = reports.tick() => {
                        self.report_wait(
                            pid,
                            started_at,
                            announced.map(|(intent, seen)| (intent, seen.elapsed())),
                        );
                    }
                }
            };
            // The child is reaped, so it no longer holds the supervisor's wait.
            self.wait.send_replace(None);
            if !fenced {
                self.fence_exited_worker();
            }
            if !reaped {
                // The leader may exit while descendants retain sockets or stderr.
                // `wait_and_sweep` ended its group before the reap, including exit 78.
                pulse.through(None, backend.finish_stderr()).await;
            }
            // The leader is reaped and its group is killed: the worker it opened is gone.
            self.worker_reaped();
            if started_at.elapsed() >= Duration::from_secs(30) {
                crashes = 0;
            }
            if status.code() == Some(78) {
                return Ok(self.refuse_on_exit_78(&backend));
            }
            // The child is gone: report it down until the next spawn or stop, not starting.
            self.state.send_replace(BackendStatus::Stopped);
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
            // A heartbeat may be in flight here: the read runs beside it, never bare.
            let applied = pulse
                .through(None, markers.after_exit_with_origin(now))
                .await?;
            // The exit path applies a marker however late it came (J8 option A); a Retire's
            // worker could not have read one written after its SIGTERM.
            if let (Some((_, source, written)), Some(sigterm_wall)) = (&applied, retired_at)
                && *written > sigterm_wall
            {
                tracing::warn!(
                    target: "gobby.daemon",
                    "marker arrived after the retire's SIGTERM; the worker shut down without it: \
                     source {source}, written {:.3} s after it",
                    written - sigterm_wall
                );
            }
            let intent = applied.map(|(intent, _, _)| intent);
            if shutdown_requested(shutdown) {
                return Ok(
                    if matches!(
                        intent,
                        Some(Intent::StopTerminals | Intent::RestartTerminals)
                    ) {
                        SupervisorExit::StopTerminals
                    } else {
                        SupervisorExit::Stopped
                    },
                );
            }
            match intent {
                Some(Intent::Stop) => return Ok(SupervisorExit::Stopped),
                Some(Intent::StopTerminals) => return Ok(SupervisorExit::StopTerminals),
                Some(Intent::RestartTerminals) => return Ok(SupervisorExit::RestartTerminals),
                Some(Intent::Restart) => {
                    crashes = 0;
                    continue;
                }
                None => {}
            }
            let delay = crash_delay(crashes);
            crashes = crashes.saturating_add(1);
            self.state.send_replace(BackendStatus::Backoff { delay });
            if let Some(exit) = pulse.back_off(delay, shutdown, &mut requests).await {
                return Ok(exit);
            }
        }
    }

    fn reset_admission(&self) {
        if let Some(driver) = self.recovery_driver() {
            driver.reset_admission();
        }
    }

    /// Ends an exited worker's admission and generation: the row never reports a dead worker's
    /// readiness, and no caller reaches its generation, through any backoff.
    fn fence_exited_worker(&self) {
        if let Some(driver) = self.recovery_driver() {
            driver.note_child_exited(&**shared());
        }
        self.end_generation();
    }

    /// Ends a worker whose leader exited on its own. Its admission and generation end at the
    /// observed exit, before the group wait; `wait_and_sweep` gives members leaving on their own
    /// the bounded wait before the kill and reaps the leader last, exit 78 included.
    async fn end_exited_worker(&self, backend: &mut BackendChild) -> Result<ExitStatus> {
        self.fence_exited_worker();
        backend.wait_and_sweep().await
    }

    /// Call only after an exit status was read for the round's child.
    fn worker_reaped(&self) {
        if let Some(driver) = self.recovery_driver() {
            driver.note_worker_reaped();
        }
    }

    /// Drains a child after a shutdown was observed, and returns the exit its intent asks for.
    async fn drain_for_shutdown(
        &self,
        backend: &mut BackendChild,
        markers: &mut IntentMarker,
        pulse: &mut Pulse<'_>,
    ) -> Result<SupervisorExit> {
        // The generation stays Open through the worker's grace, so the Stop hooks it sends then
        // are forwarded; Python closes its own admission inside that grace. Admission closes at
        // the worker's observed exit inside the grace, otherwise once it is reaped. A drain that
        // fails returns to run, whose note_child_exited closes it.
        // The worker gets no frame once its stop begins; its link stays open through the grace.
        self.stop_generation_frames();
        let pid = backend.child.id();
        // The lease keeps its heartbeat through the drain, as through the pre-release end.
        let drain = self.drain_child(backend, || self.reset_admission());
        let drained = pulse.through(None, drain).await?;
        tracing::info!(
            target: "gobby.lifecycle",
            pid,
            generation = backend.worker_generation(),
            code = ?drained.status.code(),
            signal = ?drained.status.signal(),
            leader_killed = drained.leader_killed,
            "stop drain: worker drained"
        );
        self.worker_reaped();
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
        if matches!(
            pulse.through(None, markers.after_exit(now)).await?,
            Some(Intent::StopTerminals | Intent::RestartTerminals)
        ) {
            return Ok(SupervisorExit::StopTerminals);
        }
        Ok(SupervisorExit::Stopped)
    }

    /// The exit for a child that ended with status 78, its own refusal. The refusal is sticky, and
    /// its reason is the child's last line.
    fn refuse_on_exit_78(&self, backend: &BackendChild) -> SupervisorExit {
        let reason = backend.last_line.borrow().clone();
        self.state.send_replace(BackendStatus::Refused {
            reason: if reason.is_empty() {
                "backend exited with status 78".into()
            } else {
                reason
            },
        });
        SupervisorExit::Refused
    }

    /// Logs what a live backend is still waited on; called once per report interval.
    fn report_wait(&self, pid: u32, started_at: Instant, announced: Option<(Intent, Duration)>) {
        let elapsed = started_at.elapsed().as_secs();
        let line = match announced {
            None => format!("backend pid {pid} has run {elapsed}s; waiting on its exit"),
            Some((intent, seen)) => format!(
                "backend pid {pid} has run {elapsed}s; waiting on its exit after announced {intent:?} (drains in {}s)",
                self.config.exit_grace.saturating_sub(seen).as_secs()
            ),
        };
        self.report(&line);
        self.record_progress(pid, "backend wait", started_at);
    }

    /// Adds a progress record to the startup timings file that the readiness bootstrap opened.
    /// Production has no such file, so nothing is written there outside that harness.
    fn record_progress(&self, pid: u32, stage: &str, started_at: Instant) {
        let timings = self.config.home.join("logs").join("startup-timings.jsonl");
        if !timings.is_file() {
            return;
        }
        let record = serde_json::json!({
            "pid": pid,
            "stage": stage,
            "state": "progress",
            "duration_seconds": started_at.elapsed().as_secs_f64(),
        });
        let written = std::fs::OpenOptions::new()
            .append(true)
            .open(&timings)
            .and_then(|mut file| writeln!(file, "{record}"));
        if let Err(error) = written {
            self.report(&format!("startup timings progress not recorded: {error}"));
        }
    }
}

/// Zero-based consecutive crash schedule: 1, 2, 4, 8, 16, 30, 30… seconds.
pub fn crash_delay(crashes: u32) -> Duration {
    Duration::from_secs((1u64 << crashes.min(5)).min(30))
}

fn shutdown_requested(shutdown: &watch::Receiver<bool>) -> bool {
    *shutdown.borrow() || shutdown.has_changed().is_err()
}

async fn shutdown_signal(shutdown: &mut watch::Receiver<bool>) {
    while !shutdown_requested(shutdown) {
        if shutdown.changed().await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
#[path = "backend/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "backend/drain_tests.rs"]
mod drain_tests;
#[cfg(test)]
#[path = "backend/group_exit_tests.rs"]
mod group_exit_tests;
