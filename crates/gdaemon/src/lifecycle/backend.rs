//! Native backend supervision for the runtime owner.

#[cfg(unix)]
use super::shutdown_intent::ExitReadHold;
use super::{
    pid_file::PidFileClaim,
    stop::control::{StopControl, StopRequests},
    worker_handshake::{GenerationSource, RunnerMode},
};
use crate::lease::{ActiveDaemonLease, LeaseLoss, NamedGuard, NamedLock};
use crate::lifecycle::ownership::{OwnerKey, OwnerRow, OwnerSnapshot, OwnerTableError};
use crate::lifecycle::recovery::driver::RecoveryDriver;
use crate::lifecycle::service_inventory::{
    LIFESPAN_START_ORDER, LifespanEntry, SERVICE_START_ORDER, StartEntry,
};
use crate::startup::gate::StartGate;
use crate::startup::sequence::{ContentStep, NativeContentSteps};
use anyhow::{Context, Result, ensure};
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::ActivationEntry;
use gobby_core::write_fence::WriteFence;
use gobby_terminals::write_api::TokenSlot;
use std::{
    borrow::Cow,
    collections::BTreeMap,
    ffi::OsString,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

mod chat;
#[cfg(unix)]
mod child;
#[cfg(unix)]
mod group_exit;
#[cfg(unix)]
mod handshake;
mod lifetime;
mod monitor;
mod periodic;
mod portable;
#[cfg(unix)]
mod spawn;
mod stop;
mod teardown;
#[cfg(unix)]
mod terminal_focus;
#[cfg(unix)]
mod worker_unix;

#[cfg(unix)]
pub(crate) use child::BackendChild;
use portable::lock_reporting;
// The unit tests reach this through `use super::*`; the moved child code imports its own.
#[cfg(all(test, unix))]
use std::io;

pub use gobby_core::family::BackendStatus;
pub use monitor::HEARTBEAT_LOCK_LIMIT;
pub use stop::MarkerPublish;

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
        let mut config = Self::from_command_json(home, value.as_deref())?;
        let key = gobby_core::bootstrap::BOOTSTRAP_PATH_ENV;
        if let Some(path) = std::env::var_os(key) {
            config.environment.insert(key.into(), path);
        }
        Ok(config)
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
        let mut config = Self::native(home);
        config.command = argv.into_iter().map(OsString::from).collect();
        Ok(config)
    }

    pub(crate) fn native(home: &Path) -> Self {
        Self {
            home: home.into(),
            command: Vec::new(),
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
        }
    }
}

#[cfg(unix)]
#[derive(Clone)]
pub(crate) enum BackNotices {
    Worker,
    Mailbox {
        pool: Arc<gobby_core::postgres_pool::Pool>,
        machine_id: uuid::Uuid,
    },
    Unavailable,
}

pub struct BackendSupervisor {
    lease: Option<Arc<NamedLock<ActiveDaemonLease>>>,
    /// Publishes the lease as lost without its lock; taken at each lifetime's standby check.
    loss: Option<LeaseLoss>,
    /// The machine claim. Each admitted marker writer holds a clone until it returns, so the
    /// flock outlives a cut owner while that writer can still rename.
    pid_claim: Option<Arc<PidFileClaim>>,
    config: BackendConfig,
    state: watch::Sender<BackendStatus>,
    /// The reason the supervisor is waiting now (a lease-lock holder or the backend's exit),
    /// or None when it is not waiting. The front door reports it beside the backend state.
    wait: watch::Sender<Option<String>>,
    /// Which runner the spawned workers serve. Only Rust mode runs the handshake.
    mode: RunnerMode,
    /// Assigns generations to worker sessions and no-worker recovery rounds.
    generations: GenerationSource,
    /// A test's hold on the marker read after each exit; production sets none.
    #[cfg(unix)]
    exit_read_hold: Option<ExitReadHold>,
    /// False when the lifetime holds the lease and runs its services with no backend child.
    spawns: bool,
    /// The startup predecessor gate, run on the held lease before anything is admitted.
    gate: Option<Arc<dyn StartGate>>,
    /// The write fence of the lifetime admitted last; its epoch rides each worker spawn.
    fence: Option<WriteFence>,
    chat: Option<chat::ServingChat>,
    pipeline: Option<Arc<gobby_pipelines::runs::RunControl>>,
    /// The recovery order's driver, installed by `with_recovery`. Only a Rust-mode supervisor
    /// reaches it, through `recovery_driver`.
    recovery: Option<Arc<RecoveryDriver>>,
    /// The worker start list: the compiled order unless `with_service_list` replaced it. Only a
    /// Rust-mode supervisor reaches it, through `service_list`.
    services: Cow<'static, [StartEntry]>,
    service_order: &'static [StartEntry],
    lifespan: Cow<'static, [LifespanEntry]>,
    owners: Option<Arc<OwnerSnapshot>>,

    native_templates: Option<NativeContentSteps>,
    native_landed_import: Option<ContentStep>,
    #[cfg(unix)]
    terminal_focus: Option<terminal_focus::TerminalFocus>,
    /// The lease's periodic and exchange drivers and the current-client watch.
    lease_work: periodic::LeaseWork,
    /// The one stop reservation the admin rows and the signals share.
    stop: StopControl,
    /// The committed stops, received by the supervise loop alone.
    stop_requests: tokio::sync::Mutex<StopRequests>,
    /// How W1 writes each HTTP stop's marker.
    marker_publish: Arc<dyn MarkerPublish>,
    /// The admin ports' notices, through which a restart with no worker sends HOLD.
    notices: Option<Arc<dyn crate::admin_lifecycle::ports::NoticePort>>,
    #[cfg(unix)]
    back_notices: BackNotices,
    /// A test's injected W2 SIGTERM failure, as this errno; production sets none.
    #[cfg(all(test, unix))]
    sigterm_error: Option<i32>,
    /// The result of W2 and W3 for process timing tests.
    #[cfg(all(test, unix))]
    last_drain: watch::Sender<Option<stop::DrainOutcome>>,
    /// Holds the spawn await at its return point so a request can arrive while it is pending.
    #[cfg(all(test, unix))]
    spawn_hold: Option<ExitReadHold>,
    #[cfg(test)]
    shutdown_retirement_entered: Option<Arc<tokio::sync::Notify>>,
    /// The first handshake's injected deadline for deterministic boundary tests.
    #[cfg(all(test, unix))]
    test_readiness_deadline: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<Instant>>>,
}

impl BackendSupervisor {
    pub(crate) fn bind_pipeline(&mut self, control: Arc<gobby_pipelines::runs::RunControl>) {
        control.close_admission();
        self.pipeline = Some(control);
    }

    pub(crate) fn set_native_external_mcp_address(
        &mut self,
        address: Option<std::net::SocketAddr>,
    ) {
        self.config.environment.insert(
            "GOBBY_NATIVE_EXTERNAL_MCP_ADDR".into(),
            address
                .map(|address| address.to_string())
                .unwrap_or_default()
                .into(),
        );
    }

    pub fn new(lease: ActiveDaemonLease, pid_claim: PidFileClaim, config: BackendConfig) -> Self {
        Self::with_lease(Some(Arc::new(NamedLock::new(lease))), pid_claim, config)
    }

    /// Builds a Rust-mode supervisor, whose every spawn launches the marked worker and runs its
    /// handshake.
    pub fn with_lease(
        lease: Option<Arc<NamedLock<ActiveDaemonLease>>>,
        pid_claim: PidFileClaim,
        config: BackendConfig,
    ) -> Self {
        Self::with_runner(lease, pid_claim, config, RunnerMode::Rust)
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
            pid_claim: Some(Arc::new(pid_claim)),
            config,
            state,
            wait,
            mode,
            generations: GenerationSource::default(),
            #[cfg(unix)]
            exit_read_hold: None,
            spawns: true,
            gate: None,
            fence: None,
            chat: None,
            pipeline: None,
            recovery: None,
            services: Cow::Borrowed(SERVICE_START_ORDER),
            service_order: SERVICE_START_ORDER,
            lifespan: Cow::Borrowed(LIFESPAN_START_ORDER),
            owners: None,
            native_templates: None,
            native_landed_import: None,
            #[cfg(unix)]
            terminal_focus: None,
            lease_work: periodic::LeaseWork::new(),
            stop,
            stop_requests: tokio::sync::Mutex::new(stop_requests),
            marker_publish: Arc::new(stop::FsMarkerPublish),
            notices: None,
            #[cfg(unix)]
            back_notices: BackNotices::Worker,
            #[cfg(all(test, unix))]
            sigterm_error: None,
            #[cfg(all(test, unix))]
            last_drain: watch::channel(None).0,
            #[cfg(all(test, unix))]
            spawn_hold: None,
            #[cfg(test)]
            shutdown_retirement_entered: None,
            #[cfg(all(test, unix))]
            test_readiness_deadline: std::sync::Mutex::new(None),
        }
    }

    #[cfg(all(test, unix))]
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

    #[cfg(unix)]
    pub(crate) fn with_back_notices(mut self, notices: BackNotices) -> Self {
        self.back_notices = notices;
        self
    }

    /// Installs the recovery driver. A Python-mode supervisor never reaches it.
    pub fn with_recovery(mut self, driver: Arc<RecoveryDriver>) -> Self {
        driver.monitor_readiness.set_runner_mode(self.mode);
        if let Some(owners) = &self.owners {
            driver.install_owners(Arc::clone(owners));
        }

        self.recovery = Some(driver);
        self
    }

    pub(crate) fn configure_epoch_retirement(&self, lease: &mut ActiveDaemonLease) {
        if let Some(driver) = self.recovery_handle() {
            lease.require_retirement();
            driver.install_epoch_retirement(lease);
        }
    }

    /// The stop control the admin rows and the signal path reserve and commit stops through.
    pub fn stop_control(&self) -> StopControl {
        self.stop.clone()
    }

    /// Replaces the compiled worker start list with `list`. Production keeps the compiled order.
    pub fn with_service_list(mut self, list: &'static [StartEntry]) -> Self {
        self.service_order = list;
        self.services = Cow::Borrowed(list);
        if let Some(owners) = &self.owners {
            self.services
                .to_mut()
                .retain(|&entry| !owners.native_owns(OwnerKey::Start(entry)));
        }
        self
    }

    /// Resolves the table against the daemon's startup activation.
    pub fn with_owner_table<S>(
        mut self,
        table: &[OwnerRow],
        activation: &[ActivationEntry<S>],
        ctx: &FamilyContext,
    ) -> Result<Self, OwnerTableError> {
        if self.owners.is_some() {
            return Err(OwnerTableError("ownership is already resolved"));
        }
        let owners = Arc::new(OwnerSnapshot::resolve(table, activation, ctx)?);
        self.services
            .to_mut()
            .retain(|&entry| !owners.native_owns(OwnerKey::Start(entry)));
        self.lifespan
            .to_mut()
            .retain(|&entry| !owners.native_owns(OwnerKey::Lifespan(entry)));
        if let Some(driver) = &self.recovery {
            driver.install_owners(Arc::clone(&owners));
        }
        self.owners = Some(owners);
        Ok(self)
    }

    /// The startup names sent in the worker's HTTP invocation.
    pub fn lifespan_list(&self) -> &[LifespanEntry] {
        &self.lifespan
    }

    pub(crate) fn owner_snapshot(&self) -> Option<Arc<OwnerSnapshot>> {
        self.owners.clone()
    }

    pub(crate) fn with_native_templates(mut self, templates: NativeContentSteps) -> Self {
        self.native_templates = Some(templates);
        self
    }

    /// Assign landed import to a trusted native publisher for every worker startup.
    pub fn with_native_landed_import(mut self, importer: ContentStep) -> Self {
        self.native_landed_import = Some(importer);
        self
    }

    /// The start list a spawned worker runs: none in Python mode.
    pub fn service_list(&self) -> &[StartEntry] {
        match self.mode {
            RunnerMode::Python => &[],
            RunnerMode::Rust => &self.services,
        }
    }

    /// The runner mode the worker handshake runs for.
    pub fn runner_mode(&self) -> RunnerMode {
        self.mode
    }

    pub(crate) fn native_cron_handlers(&self) -> Vec<&'static str> {
        self.owners
            .as_ref()
            .map_or_else(Vec::new, |owners| owners.native_cron_handlers())
    }

    /// The installed recovery driver, in Rust mode only. Every supervisor use of the driver goes
    /// through here, so a Python-mode supervisor never reaches it.
    pub(crate) fn recovery_driver(&self) -> Option<&RecoveryDriver> {
        self.recovery_handle().map(Arc::as_ref)
    }

    fn recovery_handle(&self) -> Option<&Arc<RecoveryDriver>> {
        self.recovery
            .as_ref()
            .filter(|_| self.mode == RunnerMode::Rust)
    }

    /// The number of generations this supervisor has drawn for its workers.
    #[cfg(all(test, unix))]
    pub(crate) fn issued_generations(&self) -> u64 {
        self.generations.issued()
    }

    pub fn subscribe(&self) -> watch::Receiver<BackendStatus> {
        self.state.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn with_shutdown_retirement_entered(
        mut self,
        entered: Arc<tokio::sync::Notify>,
    ) -> Self {
        self.shutdown_retirement_entered = Some(entered);
        self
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

#[cfg(all(test, unix))]
#[path = "backend/tests.rs"]
mod tests;

#[cfg(all(test, unix))]
#[path = "backend/ownership_tests.rs"]
mod ownership_tests;

#[cfg(all(test, unix))]
#[path = "backend/drain_tests.rs"]
mod drain_tests;
#[cfg(all(test, unix))]
#[path = "backend/group_exit_tests.rs"]
mod group_exit_tests;
