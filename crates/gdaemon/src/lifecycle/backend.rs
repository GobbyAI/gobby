//! Native backend supervision for the runtime owner.

use super::{
    pid_file::PidFileClaim,
    shutdown_intent::{ExitReadHold, Intent, IntentMarker},
    worker_handshake::{GenerationSource, RUNNER_DEFAULT, RunnerMode},
};
use crate::family_start::{Disposition, disposition};
use crate::lease::{ActiveDaemonLease, LeaseLoss, NamedGuard, NamedLock};
use crate::lifecycle::recovery::driver::RecoveryDriver;
use crate::lifecycle::services::{SERVICE_START_ORDER, StartEntry};
use crate::startup::progress::shared;
use anyhow::{Context, Result, bail, ensure};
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
    time::{Instant, interval_at, timeout},
};

mod child;
mod group_exit;
#[cfg(unix)]
mod handshake;
mod monitor;
mod periodic;
mod spawn;

use child::BackendChild;
use handshake::HandshakeStep;
use monitor::Pulse;

pub use gobby_core::family::BackendStatus;
pub use monitor::{HEARTBEAT_LOCK_LIMIT, LeaseScoped};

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
    /// The recovery order's driver, installed by `with_recovery`. Only a Rust-mode supervisor
    /// reaches it, through `recovery_driver`.
    recovery: Option<Arc<RecoveryDriver>>,
    /// The worker start list: the compiled order unless `with_service_list` replaced it. Only a
    /// Rust-mode supervisor reaches it, through `service_list`.
    services: &'static [StartEntry],
    /// The lease's periodic and exchange drivers and the current-client watch.
    lease_work: periodic::LeaseWork,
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
            recovery: None,
            services: SERVICE_START_ORDER,
            lease_work: periodic::LeaseWork::new(),
        }
    }

    /// Installs the recovery driver. A Python-mode supervisor never reaches it.
    pub fn with_recovery(mut self, driver: Arc<RecoveryDriver>) -> Self {
        driver.monitor_readiness.set_runner_mode(self.mode);
        self.recovery = Some(driver);
        self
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
    pub async fn run(&mut self, shutdown: watch::Receiver<bool>) -> Result<SupervisorExit> {
        self.run_ending(shutdown, &mut ()).await
    }

    /// [`BackendSupervisor::run`], admitting `scoped` at the lifetime's start and ending it on
    /// the lifetime's exit (None for an error) while the lease is still held, so lease-scoped
    /// work ends before release.
    pub async fn run_ending(
        &mut self,
        mut shutdown: watch::Receiver<bool>,
        scoped: &mut impl LeaseScoped,
    ) -> Result<SupervisorExit> {
        if matches!(*self.state.borrow(), BackendStatus::Refused { .. }) {
            return Ok(SupervisorExit::Refused);
        }
        if self.pid_claim.is_none() {
            return Ok(SupervisorExit::Stopped);
        }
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
            scoped.admit()?;
            self.start_lease_work()?;
            drop(guard);
            self.loss = Some(loss);
        } else {
            scoped.admit()?;
            self.start_lease_work()?;
        }
        let result = {
            let mut pulse = Pulse::new(self);
            let result = self.supervise(&mut shutdown, &mut pulse).await;
            // Clear the worker's readiness before awaiting lease-scoped teardown.
            if let Some(driver) = self.recovery_driver() {
                driver.note_child_exited(&**shared());
            }
            // The lease keeps its heartbeat through the end, so a loss during the end is published.
            // The drivers drain and join before the scoped end.
            let exit = result.as_ref().ok().copied();
            pulse.through(exit, self.end_lease_work(exit)).await;
            pulse.through(exit, scoped.end(exit)).await;
            // No heartbeat is left in flight past this point, on any exit.
            if let Err(error) = pulse.settle().await {
                tracing::warn!(target: "gobby.lifecycle", "backend lease lost before release: {error:#}");
            }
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
        let release = match &self.lease {
            _ if matches!(result, Ok(SupervisorExit::RestartTerminals)) => Ok(()),
            Some(lease) => match self.lock_lease(lease, self.config.lease_lock_limit).await {
                Ok(mut guard) => guard.release().await,
                Err(error) => Err(error),
            },
            None => Ok(()),
        };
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
        let mut crashes = 0u32;
        loop {
            tokio::select! { biased;
                _ = shutdown_signal(shutdown) => return Ok(SupervisorExit::Stopped),
                beaten = pulse.now() => {
                    if let Err(error) = beaten {
                        tracing::warn!(target: "gobby.lifecycle", "backend lease lost: {error:#}");
                        return Ok(SupervisorExit::LeaseLost);
                    }
                }
            }
            markers.before_spawn().await?;
            if shutdown_requested(shutdown) {
                return Ok(SupervisorExit::Stopped);
            }
            // The round is captured before the spawn, and the row goes pending with it. The
            // pre-spawn steps and each family's `before_spawn` then run with no worker alive.
            if let Some(driver) = self.recovery_driver() {
                driver.begin_round(&**shared());
                let ran = pulse.through(None, driver.run_pre_spawn()).await;
                // `through` can return with a heartbeat in flight or keep a heartbeat error to
                // itself, so the lease is proven again before anything is spawned on it.
                if let Err(error) = pulse.now().await {
                    tracing::warn!(target: "gobby.lifecycle", "backend lease lost: {error:#}");
                    return Ok(SupervisorExit::LeaseLost);
                }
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
                            if let Some(exit) = pulse.back_off(delay, shutdown).await {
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
                if shutdown_requested(shutdown) {
                    return Ok(SupervisorExit::Stopped);
                }
            }
            let mut backend = BackendChild::spawn(&self.config, self.spawn_generations()).await?;
            if let Some(driver) = self.recovery_driver() {
                driver.note_spawned();
            }
            let started_at = Instant::now();
            let pid = backend.child.id().context("spawned backend has no PID")?;
            self.state.send_replace(BackendStatus::Starting { pid });
            // A Rust-mode child answers its handshake before the wait loop supervises it.
            if let Some(attachment) = backend.worker.as_mut() {
                match self.await_handshake(attachment, shutdown, pulse).await {
                    HandshakeStep::Ready => self.attach_generation(backend.worker.take()),
                    HandshakeStep::Shutdown => {
                        return self
                            .drain_for_shutdown(&mut backend, &mut markers, pulse)
                            .await;
                    }
                    HandshakeStep::LeaseLost => {
                        self.reset_admission();
                        backend.drain(self.config.drain_timeout, || {}).await?;
                        self.worker_reaped();
                        self.state.send_replace(BackendStatus::Stopped);
                        return Ok(SupervisorExit::LeaseLost);
                    }
                    HandshakeStep::Failed(error) => {
                        // The child is ended and reaped here, so its status is known.
                        backend.kill_group()?;
                        let status = pulse.through(None, backend.child.wait()).await?;
                        pulse.through(None, backend.finish_stderr()).await;
                        if let Some(exit) = self.handle_handshake_failure(&error) {
                            return Ok(exit);
                        }
                        if status.code() == Some(78) {
                            return Ok(self.refuse_on_exit_78(&backend));
                        }
                        // Any other end is a lost reply: a crash. No intent is consulted before a
                        // handshake, so the next spawn follows the crash backoff directly.
                        self.state.send_replace(BackendStatus::Stopped);
                        let delay = crash_delay(crashes);
                        crashes = crashes.saturating_add(1);
                        self.state.send_replace(BackendStatus::Backoff { delay });
                        if let Some(exit) = pulse.back_off(delay, shutdown).await {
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
            // while the rest of the group is ended.
            let mut leader_exit = std::pin::pin!(group_exit::leader_exit(i32::try_from(pid)?));
            // Whether the exited worker's admission and generation were already ended.
            let mut fenced = false;
            let (status, reaped): (ExitStatus, bool) = loop {
                tokio::select! { biased;
                    _ = shutdown_signal(shutdown) => {
                        return self.drain_for_shutdown(&mut backend, &mut markers, pulse).await;
                    }
                    exited = &mut leader_exit => {
                        exited?;
                        fenced = true;
                        let end = self.end_exited_worker(&mut backend);
                        break (pulse.through(None, end).await?, false);
                    }
                    beaten = pulse.next() => {
                        if let Err(error) = beaten {
                            tracing::warn!(target: "gobby.lifecycle", "backend lease lost: {error:#}");
                            self.reset_admission();
                            // The link is retired before the worker is drained.
                            self.end_generation();
                            backend.drain(self.config.drain_timeout, || {}).await?;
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
                            let drain = backend
                                .drain(self.config.drain_timeout, || self.fence_exited_worker());
                            break (pulse.through(None, drain).await?.status, true);
                        }
                    }
                    // A Retire for the attached generation replaces its worker as a crash; a
                    // stale one, naming a replaced generation, changes nothing.
                    Some(retire) = retires.recv() => {
                        if self.retire_is_current(retire) {
                            self.end_generation();
                            backend.kill_group()?;
                            break (pulse.through(None, backend.child.wait()).await?, false);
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
            let intent = pulse.through(None, markers.after_exit(now)).await?;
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
            if let Some(exit) = pulse.back_off(delay, shutdown).await {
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
    /// observed exit, before the group wait. The leader may leave descendants that retain sockets
    /// or stderr, exit 78 included; members leaving on their own get a bounded wait before the
    /// kill, and the leader is reaped last.
    async fn end_exited_worker(&self, backend: &mut BackendChild) -> std::io::Result<ExitStatus> {
        self.fence_exited_worker();
        group_exit::end_group_then_reap(
            &mut backend.child,
            &mut backend.group,
            group_exit::GROUP_EXIT_WAIT,
        )
        .await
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
        // fails returns to run_ending, whose note_child_exited closes it.
        // The worker gets no frame once its stop begins; its link stays open through the grace.
        self.stop_generation_frames();
        let pid = backend.child.id();
        // The lease keeps its heartbeat through the drain, as through the pre-release end.
        let drained = pulse
            .through(
                None,
                backend.drain(self.config.drain_timeout, || self.reset_admission()),
            )
            .await?;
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

/// Takes `lock` for the supervisor. While another task holds it, reports through `reporter` at
/// each `interval`, and gives up once `limit` has passed, naming the holder.
async fn lock_reporting<'a, T>(
    lock: &'a NamedLock<T>,
    interval: Duration,
    limit: Duration,
    reporter: &(dyn Fn(&str) + Send + Sync),
) -> Result<NamedGuard<'a, T>> {
    let started = Instant::now();
    loop {
        let remaining = limit.saturating_sub(started.elapsed());
        if let Ok(guard) =
            timeout(interval.min(remaining), lock.lock_as("backend supervisor")).await
        {
            return Ok(guard);
        }
        // The attempt that ran out the remaining budget is the last one.
        if remaining <= interval {
            bail!(
                "backend supervisor gave up after {limit:?} waiting on the lease lock, held by {}",
                lock.holder()
            );
        }
        reporter(&format!(
            "backend supervisor waiting on the lease lock held by {}",
            lock.holder()
        ));
    }
}

#[cfg(test)]
#[path = "backend/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "backend/group_exit_tests.rs"]
mod group_exit_tests;
