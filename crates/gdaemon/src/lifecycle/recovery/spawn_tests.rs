//! A real supervisor drives the recovery order: only in Rust mode, after the five initialize
//! phases, with the start's restart horizon, again on every respawn, and with the startup row
//! pending from the start of each attempt and through each backoff. Before each spawn, with
//! no worker alive, it runs the pre-spawn steps and each family's `before_spawn`.
//!
//! The backend is the fixture worker `tests/fixtures/recovery_worker.py`, which serves the real
//! worker facade with a synthetic create and synthetic recovery ops and records each phase and
//! op call under the home. The startup row is the process's shared row; nextest runs each test
//! in its own process, so no test sees another's row.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::Router;
use gobby_core::bootstrap::{RouteBackend, RunMode};
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::{ActivationEntry, HookError, PublicRefusal, SpawnKind};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::recovery_step::{
    DrainFields, NativeRecoveryStep, Reached, RecoveryProgress, RecoveryRegistry, RecoverySlot,
    Registration, StepInput, StepOutput, StepTiming,
};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_test_support::database::start_run_database;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_postgres::NoTls;

use super::RECOVERY_ORDER;
use super::driver::RecoveryDriver;
use super::tests::{Completions, capturing};
use crate::front_door::FrontDoorState;
use crate::lease::{ActiveDaemonLease, LeaseMode, NamedLock};
use crate::lifecycle::backend::{BackendConfig, BackendStatus, BackendSupervisor, SupervisorExit};
use crate::lifecycle::pid_file::{Role, claim_pid_file};
use crate::lifecycle::services::{SERVICE_START_ORDER, StartEntry};
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::periodic::{
    AdmissionDeps, Cadence, GroupOrigin, GroupSpec, NativeFuture, NativeOutcome, NativeStep,
    NativeStop, Registry, SegmentSpec, steps,
};
use crate::startup::progress::shared;

mod back;

const DRAIN: &str = "recovery.hook_inbox_drain";
const CLASSIFY: &str = "recovery.hook_barrier_classification";
const READY: &str = "recovery.restart_recovery_ready";
const SESSION: &str = "recovery.restart_session_reconciliation";
const HANDOFF: &str = "recovery.dead_handoff_resume";
const WAKE: &str = "recovery.wake_replay_open";
const WORKTREE: &str = "recovery.worktree_delete_recovery";
const AGENT_RUN: &str = "recovery.agent_run_reconciliation";
const SANDBOX: &str = "recovery.sandbox_reaping";
const COMPLETION: &str = "recovery.completion_subscriber_recovery";
const MONITOR: &str = "recovery.agent_lifecycle_monitor";
const PIPELINE: &str = "recovery.pipeline_recovery";
const COMMUNICATIONS: &str = "services.communications_start";
/// The cron slot's op, sent past a complete barrier and a succeeded agent run step.
const CRON: &str = super::cron::CRON_RECONCILE_OP;
/// The worker ops of the order at this head, in order.
const ORDER_OPS: [&str; 16] = [
    FEEDBACK,
    DREAM,
    WORKTREE,
    COMMUNICATIONS,
    DRAIN,
    CLASSIFY,
    SESSION,
    HANDOFF,
    WAKE,
    AGENT_RUN,
    SANDBOX,
    COMPLETION,
    MONITOR,
    CRON,
    PIPELINE,
    READY,
];
/// The five initialize phases, in order, as the fixture records them.
const PHASES: [&str; 5] = [
    "storage_and_config",
    "content_refusal",
    "startup_content",
    "config_runtime",
    "runtime_services",
];
/// The bind instant every driver here is built with.
const BIND_MS: i64 = 1_000;
/// The degraded-set name of an incomplete barrier.
const BARRIER_DEGRADED: &str = "hook_replay_barrier";
/// The synthetic family the dormancy test's native steps register under.
const FAMILY: &str = "probe_family";
/// The longest a test waits for the fixture to reach a point: the harness's readiness ceiling,
/// because a loaded machine can take most of a minute to boot each fixture worker.
const SPAWN_WAIT: Duration = Duration::from_secs(300);
const POLL: Duration = Duration::from_millis(50);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A backend config whose child is the fixture worker on the checkout's interpreter.
fn fixture_config(home: &Path, script: &Value) -> BackendConfig {
    let repo_root = repo_root();
    let python = repo_root.join(".venv/bin/python");
    assert!(
        python.is_file(),
        "the spawn tests need the checkout's interpreter at {}",
        python.display()
    );
    let worker = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/recovery_worker.py");
    std::fs::write(home.join("fixture.json"), script.to_string())
        .expect("write the fixture script");
    let command =
        serde_json::to_string(&[python.display().to_string(), worker.display().to_string()])
            .expect("the argv serializes");
    let mut config =
        BackendConfig::from_command_json(home, Some(&command)).expect("the fixture config");
    config
        .environment
        .insert("PYTHONPATH".into(), repo_root.join("src").into_os_string());
    config
        .environment
        .insert("GOBBY_TEST_PROTECT".into(), "1".into());
    if let Ok(url) = std::env::var("DATABASE_URL") {
        config.environment.insert("DATABASE_URL".into(), url.into());
    }
    config.drain_timeout = Duration::from_secs(5);
    config
}

/// A driver over the compiled order with `native` registrations and the activation `entries`.
fn driver(
    ctx: &FamilyContext,
    progress: &RecoveryProgress,
    native: Vec<Registration>,
    entries: Vec<ActivationEntry<FrontDoorState>>,
) -> RecoveryDriver {
    RecoveryDriver::new(
        RECOVERY_ORDER,
        native,
        entries,
        ctx.clone(),
        progress.clone(),
        RunMode::Standalone,
        BIND_MS,
    )
}

fn supervisor(
    home: &Path,
    config: BackendConfig,
    mode: RunnerMode,
    driver: Arc<RecoveryDriver>,
) -> BackendSupervisor {
    let claim = claim_pid_file(&home.join("gobby.pid"), Role::Daemon)
        .expect("pid file is writable")
        .expect("fresh pid file is claimable");
    BackendSupervisor::with_runner(None, claim, config, mode).with_recovery(driver)
}

/// One Rust-mode supervisor over the fixture worker.
struct Rig {
    home: tempfile::TempDir,
    ctx: FamilyContext,
    progress: RecoveryProgress,
    driver: Arc<RecoveryDriver>,
    supervisor: BackendSupervisor,
}

impl Rig {
    /// A rig with no native step and no family.
    fn rust(script: Value) -> Self {
        Self::with(script, Vec::new(), Vec::new())
    }

    /// A rig whose driver holds `native` registrations and the activation `entries`.
    fn with(
        script: Value,
        native: Vec<Registration>,
        entries: Vec<ActivationEntry<FrontDoorState>>,
    ) -> Self {
        let home = tempfile::tempdir().expect("a temporary home");
        let ctx = FamilyContext::unconfigured();
        let progress = RecoveryProgress::new();
        let config = fixture_config(home.path(), &script);
        let driver = Arc::new(driver(&ctx, &progress, native, entries));
        let supervisor = supervisor(home.path(), config, RunnerMode::Rust, driver.clone());
        Self {
            home,
            ctx,
            progress,
            driver,
            supervisor,
        }
    }
}

/// Runs the supervisor's lifetime until `observe` returns, then stops it and returns what was
/// observed. The lifetime must end cleanly.
async fn supervise<T>(supervisor: &mut BackendSupervisor, observe: impl Future<Output = T>) -> T {
    supervise_to_exit(supervisor, observe).await.1
}

/// [`supervise`], also returning how the lifetime ended. A lifetime that ends on its own
/// still waits for `observe`.
async fn supervise_to_exit<T>(
    supervisor: &mut BackendSupervisor,
    observe: impl Future<Output = T>,
) -> (SupervisorExit, T) {
    let (stop, stop_rx) = watch::channel(false);
    let observed = async {
        let value = observe.await;
        let _ = stop.send(true);
        value
    };
    let (exit, value) = tokio::join!(supervisor.run(stop_rx), observed);
    (exit.expect("the supervisor's lifetime ends cleanly"), value)
}

/// Every status the supervisor published, in order, collected while it runs.
#[derive(Clone, Default)]
struct Statuses(Arc<Mutex<Vec<BackendStatus>>>);

impl Statuses {
    fn collect(supervisor: &BackendSupervisor) -> (Self, JoinHandle<()>) {
        let statuses = Self::default();
        let sink = statuses.clone();
        let mut states = supervisor.subscribe();
        let collector = tokio::spawn(async move {
            loop {
                let status = states.borrow_and_update().clone();
                lock(&sink.0).push(status);
                if states.changed().await.is_err() {
                    return;
                }
            }
        });
        (statuses, collector)
    }

    fn list(&self) -> Vec<BackendStatus> {
        lock(&self.0).clone()
    }

    fn latest_is_backoff(&self) -> bool {
        matches!(lock(&self.0).last(), Some(BackendStatus::Backoff { .. }))
    }

    fn starts(&self) -> usize {
        self.list()
            .iter()
            .filter(|status| matches!(status, BackendStatus::Starting { .. }))
            .count()
    }

    /// The statuses published after `pid` started, or `None` when it never started. A worker
    /// that crashed before it booted the fixture can come before it.
    fn after_start(&self, pid: u64) -> Option<Vec<BackendStatus>> {
        let list = self.list();
        let at = list.iter().position(
            |status| matches!(status, BackendStatus::Starting { pid: seen } if u64::from(*seen) == pid),
        )?;
        Some(list[at + 1..].to_vec())
    }

    /// Whether `first` started, then a backoff was published, then `second` started.
    fn backoff_between(&self, first: u64, second: u64) -> bool {
        let list = self.list();
        let started = |pid: u64| {
            list.iter().position(
                |status| matches!(status, BackendStatus::Starting { pid: seen } if u64::from(*seen) == pid),
            )
        };
        let (Some(first_at), Some(second_at)) = (started(first), started(second)) else {
            return false;
        };
        list[first_at..second_at]
            .iter()
            .any(|status| matches!(status, BackendStatus::Backoff { .. }))
    }

    /// Whether a backoff was published before the first start, or at all when nothing started.
    fn backoff_before_first_start(&self) -> bool {
        let list = self.list();
        let first_start = list
            .iter()
            .position(|status| matches!(status, BackendStatus::Starting { .. }))
            .unwrap_or(list.len());
        list[..first_start]
            .iter()
            .any(|status| matches!(status, BackendStatus::Backoff { .. }))
    }

    /// The reason of the refusal the supervisor published, if it published one.
    fn refused(&self) -> Option<String> {
        self.list().into_iter().find_map(|status| match status {
            BackendStatus::Refused { reason } => Some(reason),
            _ => None,
        })
    }
}

/// The recovery progress at each start the supervisor published, with whether that spawn's
/// fixture had recorded no phase yet. The k-th start is the fixture's spawn k.
#[derive(Clone, Default)]
struct StartSnapshots(Arc<Mutex<Vec<(Reached, bool)>>>);

impl StartSnapshots {
    fn collect(
        supervisor: &BackendSupervisor,
        progress: &RecoveryProgress,
        home: &Path,
    ) -> (Self, JoinHandle<()>) {
        let snapshots = Self::default();
        let sink = snapshots.clone();
        let progress = progress.clone();
        let home = home.to_path_buf();
        let mut states = supervisor.subscribe();
        let collector = tokio::spawn(async move {
            loop {
                let starting =
                    matches!(*states.borrow_and_update(), BackendStatus::Starting { .. });
                if starting {
                    let reached = progress.current();
                    let mut taken = lock(&sink.0);
                    let spawn = u64::try_from(taken.len() + 1).unwrap_or(u64::MAX);
                    let no_phase = spawn_records(&home, spawn, "phase").is_empty();
                    taken.push((reached, no_phase));
                }
                if states.changed().await.is_err() {
                    return;
                }
            }
        });
        (snapshots, collector)
    }

    fn list(&self) -> Vec<(Reached, bool)> {
        lock(&self.0).clone()
    }
}

/// The fixture's records: each finished phase and each op call, in order.
fn records(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("ops.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The records of spawn `spawn` of `kind`.
fn spawn_records(home: &Path, spawn: u64, kind: &str) -> Vec<Value> {
    records(home)
        .into_iter()
        .filter(|record| record["spawn"] == json!(spawn) && record["kind"] == json!(kind))
        .collect()
}

fn names(records: &[Value]) -> Vec<String> {
    records
        .iter()
        .map(|record| record["name"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// Spawn `spawn`'s phases and ops, in the order the fixture recorded them.
fn spawn_sequence(home: &Path, spawn: u64) -> Vec<String> {
    names(
        &records(home)
            .into_iter()
            .filter(|record| record["spawn"] == json!(spawn))
            .collect::<Vec<_>>(),
    )
}

fn spawn_ops(home: &Path, spawn: u64) -> Vec<String> {
    names(&spawn_records(home, spawn, "op"))
}

/// Spawn `spawn`'s call of `op`.
fn op_call(home: &Path, spawn: u64, op: &str) -> Option<Value> {
    spawn_records(home, spawn, "op")
        .into_iter()
        .find(|record| record["name"] == json!(op))
}

fn spawn_pid(home: &Path, spawn: u64) -> Option<u64> {
    records(home)
        .into_iter()
        .find(|record| record["spawn"] == json!(spawn))
        .and_then(|record| record["pid"].as_u64())
}

/// The pids that recorded an op call.
fn op_pids(home: &Path) -> BTreeSet<u64> {
    records(home)
        .into_iter()
        .filter(|record| record["kind"] == json!("op"))
        .filter_map(|record| record["pid"].as_u64())
        .collect()
}

fn failed_steps(home: &Path, spawn: u64) -> Option<Value> {
    op_call(home, spawn, READY).map(|call| call["params"]["failed_steps"].clone())
}

/// Whether spawn `spawn` finished every initialize phase: the positive control that the
/// fixture booted and the supervisor drove its phases.
fn phases_ran(home: &Path, spawn: u64) -> bool {
    names(&spawn_records(home, spawn, "phase")) == PHASES
}

/// The shared startup row's `restart_recovery_pending`.
fn recovery_pending() -> bool {
    let body: Value = serde_json::from_slice(&shared().body()).expect("the row body is JSON");
    body["restart_recovery_pending"]
        .as_bool()
        .expect("the row carries restart_recovery_pending")
}

/// Polls `probe` until it holds or `ceiling` passes; returns whether it held.
async fn wait_until(ceiling: Duration, mut probe: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + ceiling;
    loop {
        if probe() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// A native step that answers each call from its zero-based call index.
struct Scripted {
    calls: AtomicUsize,
    answer: fn(usize) -> Result<StepOutput, HookError>,
}

impl Scripted {
    fn new(answer: fn(usize) -> Result<StepOutput, HookError>) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            answer,
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl NativeRecoveryStep for Scripted {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let answer = (self.answer)(call);
        Box::pin(async move { answer })
    }
}

fn fatal(relaunch_could_clear: bool) -> HookError {
    HookError::Fatal {
        message: "probe fatal".into(),
        relaunch_could_clear,
    }
}

/// The registrations with `step` as the one pre-spawn step, under the synthetic family.
fn pre_spawn_step(step: Arc<dyn NativeRecoveryStep>) -> Vec<Registration> {
    let registry = RecoveryRegistry::default();
    registry
        .register(
            FAMILY,
            RecoverySlot::PendingInteractionExpire,
            StepTiming::EveryStart,
            step,
        )
        .expect("the pre-spawn slot takes one registration");
    registry.freeze()
}

/// What a pre-spawn step saw when it ran.
#[derive(Clone, Debug)]
struct Sighting {
    /// The last pid the fixture recorded, if any worker recorded one.
    last_pid: Option<u64>,
    /// Whether that pid still named a process.
    alive: bool,
    /// Whether the supervisor's status was `Starting`.
    starting: bool,
}

/// A native pre-spawn step that records whether a worker was alive when it ran.
#[derive(Default)]
struct Liveness {
    /// The home and the supervisor's status, bound once the supervisor exists.
    watch: OnceLock<(PathBuf, watch::Receiver<BackendStatus>)>,
    seen: Mutex<Vec<Sighting>>,
}

impl Liveness {
    fn bind(&self, home: &Path, states: watch::Receiver<BackendStatus>) {
        assert!(
            self.watch.set((home.to_path_buf(), states)).is_ok(),
            "the probe is bound once"
        );
    }

    fn sightings(&self) -> Vec<Sighting> {
        lock(&self.seen).clone()
    }
}

/// Whether `pid` names a process: `kill(pid, 0)` did not fail with ESRCH.
fn process_exists(pid: u64) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 delivers nothing; the call only reports whether the pid names a process.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

impl NativeRecoveryStep for Liveness {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        let sighting = match self.watch.get() {
            Some((home, states)) => {
                let last_pid = records(home)
                    .iter()
                    .rev()
                    .find_map(|record| record["pid"].as_u64());
                Sighting {
                    last_pid,
                    alive: last_pid.is_some_and(process_exists),
                    starting: matches!(*states.borrow(), BackendStatus::Starting { .. }),
                }
            }
            None => Sighting {
                last_pid: None,
                alive: false,
                starting: false,
            },
        };
        lock(&self.seen).push(sighting);
        Box::pin(async { Ok(StepOutput::Done) })
    }
}

/// A synthetic static family that records spawn kinds and healthy starts.
#[derive(Default)]
struct SpawnKinds {
    seen: Mutex<Vec<SpawnKind>>,
    healthy: AtomicUsize,
}

impl SpawnKinds {
    fn seen(&self) -> Vec<SpawnKind> {
        lock(&self.seen).clone()
    }

    fn healthy_calls(&self) -> usize {
        self.healthy.load(Ordering::SeqCst)
    }
}

impl RouteFamily<FrontDoorState> for SpawnKinds {
    fn name(&self) -> &'static str {
        "probe_spawn_family"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn before_spawn<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        spawn: SpawnKind,
    ) -> BoxFut<'a, Result<(), HookError>> {
        lock(&self.seen).push(spawn);
        Box::pin(async { Ok(()) })
    }

    fn after_healthy<'a>(&'a self, _ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async {
            self.healthy.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}

/// A leaked `SpawnKinds` family and the one native activation entry that holds it.
fn spawn_kinds() -> (&'static SpawnKinds, Vec<ActivationEntry<FrontDoorState>>) {
    let family: &'static SpawnKinds = Box::leak(Box::new(SpawnKinds::default()));
    let entries = vec![ActivationEntry {
        family,
        backend: RouteBackend::Native,
    }];
    (family, entries)
}

/// The drain fields of an empty inbox: an output the pre-spawn slot does not take.
fn empty_drain() -> DrainFields {
    DrainFields {
        replayed: 0,
        timed_out: false,
        unresolved_run_ids: Vec::new(),
        unresolved_session_ids: Vec::new(),
        residue_hook_count: 0,
        live_hook_count: 0,
        receipt_count: 0,
    }
}

/// What a Rust-mode run with a failing pre-spawn step showed after spawn 1's order.
struct FailedPreSpawn {
    home: tempfile::TempDir,
    ctx: FamilyContext,
    statuses: Statuses,
    /// Whether spawn 1 called its readiness op.
    reached: bool,
    /// The row's `restart_recovery_pending` after the order.
    pending: bool,
}

/// Runs a clean fixture order with `step` as the pre-spawn step until spawn 1's readiness op,
/// then watches three times the first crash backoff for a replacement.
async fn run_with_failing_pre_spawn(step: Arc<dyn NativeRecoveryStep>) -> FailedPreSpawn {
    let mut rig = Rig::with(json!({}), pre_spawn_step(step), Vec::new());
    let home = rig.home.path().to_path_buf();
    let (statuses, collector) = Statuses::collect(&rig.supervisor);
    let (reached, pending) = supervise(&mut rig.supervisor, async {
        let reached = wait_until(SPAWN_WAIT, || op_call(&home, 1, READY).is_some()).await;
        if reached {
            wait_until(Duration::from_secs(3), || statuses.starts() > 1).await;
        }
        (reached, recovery_pending())
    })
    .await;
    collector.abort();
    // The temporary home moves out of the rig, so the records stay readable.
    FailedPreSpawn {
        home: rig.home,
        ctx: rig.ctx.clone(),
        statuses,
        reached,
        pending,
    }
}

/// A Rust-mode supervisor runs the compiled start list after the five phases, then the order's
/// worker ops. The fixture's index is not ready, so the code index tasks are not started.
#[tokio::test]
async fn rust_mode_runs_the_order_after_the_phases() {
    let mut rig = Rig::rust(json!({}));
    let home = rig.home.path().to_path_buf();
    supervise(
        &mut rig.supervisor,
        wait_until(SPAWN_WAIT, || op_call(&home, 1, READY).is_some()),
    )
    .await;
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    let starts = SERVICE_START_ORDER
        .iter()
        .filter(|entry| **entry != StartEntry::CodeIndexTasks)
        .map(|entry| format!("services.start.{}", entry.name()));
    let expected: Vec<String> = PHASES
        .iter()
        .map(|name| (*name).to_owned())
        .chain(starts)
        .chain(ORDER_OPS.iter().map(|name| (*name).to_owned()))
        .collect();
    assert_eq!(
        spawn_sequence(&home, 1),
        expected,
        "the start list follows the runtime_services phase, and the order follows the list"
    );
}

#[tokio::test]
async fn worker_published_config_is_adopted_before_first_service() -> Result<()> {
    use gobby_core::family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, config_channel,
    };
    use gobby_core::grant::deployment_token;
    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::schema::{SchemaRunner, schema_identity};
    use gobby_test_support::database::start_migrated_run_database;

    use crate::family_start::{ActiveConfigSource, ConfigEpochSource};

    let database = tokio::task::spawn_blocking(|| -> Result<_> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let identity = schema_identity();
        Ok(start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut connection = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut connection, "public")?.apply()?;
                Ok(())
            },
        )?)
    })
    .await??;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-worker-config-order-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let home = tempfile::tempdir()?;
    let token = deployment_token(home.path());
    let source: Arc<dyn ConfigEpochSource> = Arc::new(ActiveConfigSource {
        pool: Arc::clone(&pool),
        token: token.clone(),
    });
    let mut extensions = Extensions::new();
    extensions.insert(Arc::clone(&source));
    let unpublished = ConfigEpoch::unpublished();
    let (config_publisher, config) = config_channel(unpublished.clone());
    let ctx = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::clone(&pool)),
        config,
        home: home.path().to_owned(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let first_service = format!("services.start.{}", SERVICE_START_ORDER[0].name());
    let fixture = json!({"park_create": true, (first_service): {"park": true}});
    let config = fixture_config(home.path(), &fixture);
    let progress = RecoveryProgress::new();
    let driver = Arc::new(driver(&ctx, &progress, Vec::new(), Vec::new()));
    // Start only the Worker supervisor so the front door's periodic poller cannot advance the epoch.
    let mut supervisor = supervisor(home.path(), config, RunnerMode::Rust, driver)
        .with_native_families::<FrontDoorState>(&ctx, &[]);

    let observe = async {
        ensure!(
            wait_until(SPAWN_WAIT, || home.path().join("create-parked").exists()).await,
            "Worker parked inside its final initialization phase"
        );
        let document = json!({
            "desired_values": {},
            "active_values": {"test_mode": true},
            "desired_overrides": {},
            "pending_restart_keys": [],
            "failed_live_keys": {},
            "desired_bindings": {},
            "active_bindings": {},
        });
        let stored = timeout(SPAWN_WAIT, async {
            pool.get()
                .await?
                .execute(
                    "INSERT INTO config_active_state (deployment_token, revision, state)
                     VALUES ($1, 1, $2::text::jsonb)",
                    &[&token, &document.to_string()],
                )
                .await?;
            source.read().await
        })
        .await
        .context("publish and read the isolated active row while create is parked")??;
        ensure!(
            stored.revision == 1 && stored.active_values.get("test_mode") == Some(&json!(true)),
            "fixture published the active row"
        );
        ensure!(
            ctx.config_epoch() == unpublished,
            "Rust is still unpublished during create"
        );
        std::fs::write(home.path().join("create-release"), "")?;
        ensure!(
            wait_until(SPAWN_WAIT, || home.path().join("op-parked").exists()).await,
            "Worker reached its first service start"
        );
        let during = ctx.config_epoch();
        ensure!(
            during == stored,
            "Rust must adopt the active row before starting services (expected revision {}, got {})",
            stored.revision,
            during.revision
        );
        Ok::<_, anyhow::Error>(())
    };
    supervise(&mut supervisor, async {
        let observed = observe.await;
        let release_create = std::fs::write(home.path().join("create-release"), "");
        let release_service = std::fs::write(home.path().join("op-release"), "");
        observed?;
        release_create?;
        release_service?;
        Ok::<_, anyhow::Error>(())
    })
    .await
}

/// The every-start steps run again on a respawn.
#[tokio::test]
async fn every_start_steps_run_again_on_respawn() {
    let mut rig = Rig::rust(json!({"by_spawn": {"1": {"exit_after": READY}}}));
    let home = rig.home.path().to_path_buf();
    supervise(
        &mut rig.supervisor,
        wait_until(SPAWN_WAIT, || op_call(&home, 2, READY).is_some()),
    )
    .await;
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert_eq!(spawn_ops(&home, 1), ORDER_OPS, "spawn 1 ran the order");
    assert_eq!(
        spawn_ops(&home, 2),
        ORDER_OPS,
        "spawn 2 ran the order again"
    );
    assert_ne!(
        spawn_pid(&home, 1),
        spawn_pid(&home, 2),
        "spawn 2 is a new worker"
    );
}

/// A respawn drains with the instant its phases ended, not the bind instant.
#[tokio::test]
async fn a_respawn_drains_with_the_phase_end_horizon() {
    let mut rig = Rig::rust(json!({"by_spawn": {"1": {"exit_after": READY}}}));
    let home = rig.home.path().to_path_buf();
    supervise(
        &mut rig.supervisor,
        wait_until(SPAWN_WAIT, || op_call(&home, 2, DRAIN).is_some()),
    )
    .await;
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    let first = op_call(&home, 1, DRAIN).expect("spawn 1 drained");
    assert_eq!(
        first["params"]["restart_horizon_ms"],
        json!(BIND_MS),
        "the first spawn drains with the bind instant"
    );
    let drain = op_call(&home, 2, DRAIN).expect("spawn 2 drained");
    let horizon = drain["params"]["restart_horizon_ms"]
        .as_i64()
        .expect("the drain carries its horizon");
    let phase_end = spawn_records(&home, 2, "phase")
        .into_iter()
        .find(|record| record["name"] == json!("runtime_services"))
        .and_then(|record| record["ms"].as_i64())
        .expect("spawn 2 recorded its runtime_services phase");
    let drained_at = drain["ms"]
        .as_i64()
        .expect("the drain call carries its instant");
    assert!(
        phase_end <= horizon && horizon <= drained_at,
        "spawn 2's horizon {horizon} lies between its phase-5 reply {phase_end} and its drain \
         call {drained_at}"
    );
}

/// A failed drain still reaches readiness with the failure, the incomplete barrier replaces
/// the worker, and only the replacement opens readiness.
#[tokio::test]
async fn a_failed_drain_reaches_readiness_with_the_failure_and_replaces_the_worker() {
    let mut rig = Rig::rust(json!({
        "by_spawn": {"1": {(DRAIN): {"op_failed": "probe drain failure"}}}
    }));
    let home = rig.home.path().to_path_buf();
    let (statuses, collector) = Statuses::collect(&rig.supervisor);
    let replacement_ready = supervise(
        &mut rig.supervisor,
        wait_until(SPAWN_WAIT, || {
            op_call(&home, 2, READY).is_some() && !recovery_pending()
        }),
    )
    .await;
    collector.abort();
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert_eq!(
        spawn_ops(&home, 1),
        [
            FEEDBACK,
            DREAM,
            WORKTREE,
            COMMUNICATIONS,
            DRAIN,
            SESSION,
            HANDOFF,
            AGENT_RUN,
            SANDBOX,
            MONITOR,
            PIPELINE,
            READY,
        ],
        "spawn 1 skips the classification and withholds the wake and completion steps after \
         the failed drain, and still reaches readiness"
    );
    assert_eq!(
        failed_steps(&home, 1),
        Some(json!([
            "hook_inbox_drain",
            "periodic_monitor_not_admittable"
        ]))
    );
    let first = spawn_pid(&home, 1).expect("spawn 1 recorded its pid");
    let second = spawn_pid(&home, 2).expect("a replacement worker ran");
    assert_ne!(first, second, "the replacement is a new pid");
    assert!(
        statuses.backoff_between(first, second),
        "the supervisor backed off between the two workers: {:?}",
        statuses.list()
    );
    assert_eq!(
        spawn_ops(&home, 2),
        ORDER_OPS,
        "the replacement runs the whole order"
    );
    assert_eq!(failed_steps(&home, 2), Some(json!([])));
    assert!(
        replacement_ready,
        "the replacement's order marks the row ready"
    );
}

/// A returned lookup failure is an incomplete barrier: the worker is replaced, the row stays
/// pending through the backoff, and the barrier is marked degraded until the replacement's
/// complete barrier clears it.
#[tokio::test]
async fn an_incomplete_barrier_replaces_the_worker_and_the_replacement_reaches_readiness() {
    let lookup_failed = json!({
        "settled": false,
        "session_recovery_safe": false,
        "excluded_session_ids": [],
        "queued_run_ids": [],
        "queued_session_ids": [],
    });
    let mut rig = Rig::rust(json!({
        "by_spawn": {"1": {(CLASSIFY): {"reply": lookup_failed}}}
    }));
    let home = rig.home.path().to_path_buf();
    let ctx = rig.ctx.clone();
    let (statuses, collector) = Statuses::collect(&rig.supervisor);
    let mut in_backoff: Option<(bool, bool)> = None;
    let replacement_ready = supervise(
        &mut rig.supervisor,
        wait_until(SPAWN_WAIT, || {
            // The backoff after spawn 1's order, not one after a worker that never booted.
            if in_backoff.is_none()
                && op_call(&home, 1, READY).is_some()
                && statuses.latest_is_backoff()
            {
                in_backoff = Some((
                    recovery_pending(),
                    ctx.degraded().contains(BARRIER_DEGRADED),
                ));
            }
            op_call(&home, 2, READY).is_some() && !recovery_pending()
        }),
    )
    .await;
    collector.abort();
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert_eq!(
        failed_steps(&home, 1),
        Some(json!([
            "hook_barrier_classification",
            "periodic_monitor_not_admittable"
        ])),
        "spawn 1's readiness names the classification and the monitor gate"
    );
    assert_eq!(
        in_backoff,
        Some((true, true)),
        "through the backoff the row is pending and the barrier is degraded"
    );
    let first = spawn_pid(&home, 1).expect("spawn 1 recorded its pid");
    let second = spawn_pid(&home, 2).expect("a replacement worker ran");
    assert_ne!(first, second, "the replacement is a new pid");
    assert_eq!(
        spawn_ops(&home, 2),
        ORDER_OPS,
        "the replacement runs the order from the drain"
    );
    assert_eq!(failed_steps(&home, 2), Some(json!([])));
    assert!(
        replacement_ready,
        "the replacement's order marks the row ready"
    );
    assert!(
        !ctx.degraded().contains(BARRIER_DEGRADED),
        "the replacement's complete barrier clears the degraded mark"
    );
}

/// A failed slot outside the barrier does not end the attempt: a failed readiness op keeps the
/// worker, and the row stays pending.
#[tokio::test]
async fn a_failed_ready_op_keeps_the_worker_and_the_row_pending() {
    let mut rig = Rig::rust(json!({(READY): {"op_failed": "probe ready failure"}}));
    let home = rig.home.path().to_path_buf();
    let (statuses, collector) = Statuses::collect(&rig.supervisor);
    let observed = supervise(&mut rig.supervisor, async {
        let reached = wait_until(SPAWN_WAIT, || op_call(&home, 1, READY).is_some()).await;
        if reached {
            // Watch three times the first crash backoff for a replacement; none may come.
            wait_until(Duration::from_secs(3), || op_pids(&home).len() > 1).await;
        }
        (reached, recovery_pending())
    })
    .await;
    collector.abort();
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    let (reached, pending) = observed;
    assert!(reached, "spawn 1 called the readiness op");
    assert_eq!(
        op_pids(&home).len(),
        1,
        "every op call came from the first worker"
    );
    let first = spawn_pid(&home, 1).expect("spawn 1 recorded its pid");
    let after = statuses
        .after_start(first)
        .expect("the supervisor reported the first worker's start");
    assert!(
        after.iter().all(|status| !matches!(
            status,
            BackendStatus::Backoff { .. } | BackendStatus::Starting { .. }
        )),
        "the first worker was kept: no backoff and no second start followed it: {after:?}"
    );
    assert!(pending, "the row stays pending after a failed readiness op");
}

/// A respawn parked inside its initialize phases reports recovery pending, not the previous
/// worker's readiness.
#[tokio::test]
async fn a_respawn_parked_in_initialization_reports_recovery_pending() {
    let mut rig = Rig::rust(json!({
        "by_spawn": {"1": {"exit_after": READY}, "2": {"park_create": true}}
    }));
    let home = rig.home.path().to_path_buf();
    let (first_ready, parked_pending) = supervise(&mut rig.supervisor, async {
        let first_ready = wait_until(SPAWN_WAIT, || !recovery_pending()).await;
        let mut parked_pending = None;
        if first_ready && wait_until(SPAWN_WAIT, || home.join("create-parked").exists()).await {
            parked_pending = Some(recovery_pending());
        }
        std::fs::write(home.join("create-release"), "").expect("release the parked create");
        (first_ready, parked_pending)
    })
    .await;
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert!(first_ready, "spawn 1's clean order marks the row ready");
    assert_eq!(
        parked_pending,
        Some(true),
        "spawn 2, parked in its phases, reports recovery pending"
    );
}

/// A worker that died after its clean order reports recovery pending during the backoff, not its
/// readiness.
#[tokio::test]
async fn a_dead_worker_reports_recovery_pending_during_its_backoff() {
    let mut rig = Rig::rust(json!({"exit_after": READY, "exit_status": 1}));
    let home = rig.home.path().to_path_buf();
    let (statuses, collector) = Statuses::collect(&rig.supervisor);
    let (first_ready, backoff_pending) = supervise(&mut rig.supervisor, async {
        let first_ready = wait_until(SPAWN_WAIT, || !recovery_pending()).await;
        let mut backoff_pending = None;
        if first_ready
            && wait_until(SPAWN_WAIT, || {
                statuses.latest_is_backoff() && op_pids(&home).len() == 1
            })
            .await
        {
            backoff_pending = Some(recovery_pending());
        }
        (first_ready, backoff_pending)
    })
    .await;
    collector.abort();
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert!(first_ready, "spawn 1's clean order marks the row ready");
    assert_eq!(
        backoff_pending,
        Some(true),
        "the row reports recovery pending during the backoff after the worker died"
    );
}

const PARKS_ON_STOP: &str = "parks-on-stop";

/// A native step that, once its driver asks it to stop, says so and waits for `proceed`.
#[derive(Clone)]
struct ParksOnStop {
    stopping: Arc<Notify>,
    proceed: Arc<Notify>,
}

impl NativeStep for ParksOnStop {
    fn run(&self, mut stop: NativeStop) -> NativeFuture {
        let (stopping, proceed) = (Arc::clone(&self.stopping), Arc::clone(&self.proceed));
        Box::pin(async move {
            stop.stopped().await;
            stopping.notify_one();
            proceed.notified().await;
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            }
        })
    }
}

#[tokio::test]
async fn a_lost_lease_reports_recovery_pending_during_teardown() -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = start_run_database(&guard)?;
    let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
    let connection = tokio::spawn(connection);
    client
        .batch_execute(
            "CREATE TABLE deployment_runtime \
             (deployment_token text PRIMARY KEY, fencing_epoch bigint NOT NULL, \
             grant_signing_secret text NOT NULL, epoch_updated_at timestamptz NOT NULL)",
        )
        .await?;
    connection.abort();

    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-recovery-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?);
    let mut lease = ActiveDaemonLease::new(pool, "recovery-test", "test", LeaseMode::Hub)?;
    ensure!(lease.try_acquire().await?, "fixture must hold the lease");
    let loss = lease.loss();
    let lease = Arc::new(NamedLock::new(lease));

    let home = tempfile::tempdir()?;
    // The worker stays up: on a lost lease the supervisor itself revokes readiness, before the
    // lease's periodic work ends.
    let config = fixture_config(home.path(), &json!({}));
    let claim =
        claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)?.context("PID claim")?;
    let driver = driver(
        &FamilyContext::unconfigured(),
        &RecoveryProgress::new(),
        Vec::new(),
        Vec::new(),
    );
    let (stopping, proceed) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let probe = ParksOnStop {
        stopping: Arc::clone(&stopping),
        proceed: Arc::clone(&proceed),
    };
    let mut supervisor =
        BackendSupervisor::with_runner(Some(lease), claim, config, RunnerMode::Rust)
            .with_recovery(Arc::new(driver))
            .with_periodic(
                move || {
                    let mut groups = steps::groups();
                    groups.push(GroupSpec {
                        group: PARKS_ON_STOP.to_owned(),
                        origin: GroupOrigin::LeaseNative,
                        segments: vec![SegmentSpec::Native {
                            step: PARKS_ON_STOP.to_owned(),
                            skip_rest_on_error: false,
                            error_scope: "pass".to_owned(),
                        }],
                        slots: Vec::new(),
                        node_slots: None,
                        hub_only: false,
                        iteration_timeout: None,
                        cadence: Cadence {
                            first_run: Duration::ZERO,
                            next: Duration::from_secs(60),
                        },
                    });
                    let registry = Arc::new(Registry::new(groups));
                    registry
                        .bind_native(PARKS_ON_STOP, Arc::new(probe.clone()))
                        .expect("the probe binds before the driver starts");
                    registry
                },
                AdmissionDeps { hub: false },
            );
    let (_stop, stop_rx) = watch::channel(false);
    let observe = async {
        ensure!(
            wait_until(SPAWN_WAIT, || {
                op_call(home.path(), 1, READY).is_some() && !recovery_pending()
            })
            .await,
            "the worker's recovery order must mark the row ready"
        );
        loss.publish();
        timeout(SPAWN_WAIT, stopping.notified())
            .await
            .context("the lease's periodic work never began to end")?;
        assert!(
            recovery_pending(),
            "the row must report pending while the lost lease's periodic work ends"
        );
        proceed.notify_one();
        Ok(())
    };
    let (exit, ()) = tokio::try_join!(supervisor.run(stop_rx), observe)?;
    assert_eq!(exit, SupervisorExit::LeaseLost);
    assert!(recovery_pending(), "the row stays pending after teardown");
    Ok(())
}

/// The pre-spawn step runs once before each of three spawns, each time with no worker alive
/// and before the supervisor reports the new child starting.
#[tokio::test]
async fn pre_spawn_step_runs_with_no_worker_alive_at_each_start_and_respawn() {
    let probe = Arc::new(Liveness::default());
    let mut rig = Rig::with(
        json!({"by_spawn": {"1": {"exit_after": READY}, "2": {"exit_after": READY}}}),
        pre_spawn_step(probe.clone()),
        Vec::new(),
    );
    let home = rig.home.path().to_path_buf();
    probe.bind(&home, rig.supervisor.subscribe());
    let (statuses, collector) = Statuses::collect(&rig.supervisor);
    let third_ready = supervise(
        &mut rig.supervisor,
        wait_until(SPAWN_WAIT, || op_call(&home, 3, READY).is_some()),
    )
    .await;
    collector.abort();
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert!(third_ready, "spawn 3 ran its order");
    let seen = probe.sightings();
    assert_eq!(
        seen.len(),
        statuses.starts(),
        "the pre-spawn step ran once per spawn: {seen:?}"
    );
    for (index, sighting) in seen.iter().enumerate() {
        assert!(
            !sighting.starting,
            "run {index} came before the supervisor reported a starting child: {sighting:?}"
        );
        assert!(
            !sighting.alive,
            "run {index} saw no live worker: {sighting:?}"
        );
        if index > 0 {
            assert!(
                sighting.last_pid.is_some(),
                "run {index} saw the previous worker's recorded pid: {sighting:?}"
            );
        }
    }
}

/// On each spawn the pre-spawn pass publishes its slot before the worker records its first
/// phase, and the worker order does not run the step again.
#[tokio::test]
async fn the_pre_spawn_pass_publishes_its_slot_before_the_worker_order() {
    let step = Scripted::new(|_| Ok(StepOutput::Done));
    let mut rig = Rig::with(
        json!({"by_spawn": {"1": {"exit_after": READY}}}),
        pre_spawn_step(step.clone()),
        Vec::new(),
    );
    let home = rig.home.path().to_path_buf();
    let (snapshots, watcher) = StartSnapshots::collect(&rig.supervisor, &rig.progress, &home);
    let (statuses, collector) = Statuses::collect(&rig.supervisor);
    let second_ready = supervise(
        &mut rig.supervisor,
        wait_until(SPAWN_WAIT, || op_call(&home, 2, READY).is_some()),
    )
    .await;
    watcher.abort();
    collector.abort();
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert!(second_ready, "spawn 2 ran its order");
    let taken = snapshots.list();
    assert_eq!(
        taken.len(),
        statuses.starts(),
        "one snapshot per start: {taken:?}"
    );
    for (reached, no_phase) in &taken {
        assert!(
            no_phase,
            "spawn {}'s snapshot preceded its first phase",
            reached.spawn
        );
        assert_eq!(
            reached.last,
            Some(RecoverySlot::PendingInteractionExpire),
            "spawn {} published its pre-spawn slot before its worker order: {reached:?}",
            reached.spawn
        );
    }
    assert_eq!(
        step.calls(),
        statuses.starts(),
        "after the order the pre-spawn step ran once per spawn"
    );
}

/// A family's `before_spawn` sees the first start, then a respawn.
#[tokio::test]
async fn before_spawn_sees_first_start_then_respawn() {
    let (family, entries) = spawn_kinds();
    let mut rig = Rig::with(
        json!({"by_spawn": {"1": {"exit_after": READY}}}),
        Vec::new(),
        entries,
    );
    let home = rig.home.path().to_path_buf();
    let second_ready = supervise(
        &mut rig.supervisor,
        wait_until(SPAWN_WAIT, || op_call(&home, 2, READY).is_some()),
    )
    .await;
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert!(second_ready, "spawn 2 ran its order");
    assert_eq!(
        family.seen(),
        [SpawnKind::FirstStart, SpawnKind::Respawn],
        "before_spawn saw the first start, then the respawn"
    );
}

/// A round whose pre-spawn pass failed fatally spawned nothing, so the next round is still the
/// first start: its `before_spawn` sees `FirstStart` and its drain takes the bind instant.
#[tokio::test]
async fn a_round_that_spawned_nothing_keeps_first_start() {
    let step = Scripted::new(|call| {
        if call == 0 {
            Err(fatal(true))
        } else {
            Ok(StepOutput::Done)
        }
    });
    let (family, entries) = spawn_kinds();
    let mut rig = Rig::with(json!({}), pre_spawn_step(step.clone()), entries);
    let home = rig.home.path().to_path_buf();
    let drained = supervise(
        &mut rig.supervisor,
        wait_until(SPAWN_WAIT, || op_call(&home, 1, DRAIN).is_some()),
    )
    .await;
    assert!(drained, "the first worker drained");
    assert_eq!(
        family.seen(),
        [SpawnKind::FirstStart],
        "the round that spawned nothing ran no before_spawn, and the next round's saw the \
         first start"
    );
    assert_eq!(
        step.calls(),
        2,
        "the first round's pass failed fatally and the next round ran it again"
    );
    let drain = op_call(&home, 1, DRAIN).expect("spawn 1 drained");
    assert_eq!(
        drain["params"]["restart_horizon_ms"],
        json!(BIND_MS),
        "the first worker drains with the whole start's bind instant"
    );
}

/// A shutdown requested before the spawn runs no pre-spawn step and begins no round. The
/// positive control is the same driver's earlier lifetime, which ran the step once.
#[tokio::test]
async fn a_shutdown_requested_before_spawn_runs_no_pre_spawn_step() {
    let step = Scripted::new(|_| Ok(StepOutput::Done));
    let mut rig = Rig::with(json!({}), pre_spawn_step(step.clone()), Vec::new());
    let home = rig.home.path().to_path_buf();
    let ready = supervise(
        &mut rig.supervisor,
        wait_until(SPAWN_WAIT, || op_call(&home, 1, READY).is_some()),
    )
    .await;
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert!(ready, "spawn 1 ran its order");
    assert_eq!(
        step.calls(),
        1,
        "a running lifetime ran the pre-spawn step before its spawn"
    );
    let mut stopping = supervisor(
        &home,
        fixture_config(&home, &json!({})),
        RunnerMode::Rust,
        rig.driver.clone(),
    );
    let (stop, stop_rx) = watch::channel(true);
    let exit = stopping
        .run(stop_rx)
        .await
        .expect("the stopping lifetime ends cleanly");
    drop(stop);
    assert_eq!(exit, SupervisorExit::Stopped, "the lifetime stopped");
    assert_eq!(
        step.calls(),
        1,
        "a shutdown requested before the spawn ran no pre-spawn step"
    );
    assert_eq!(rig.driver.round().n, 1, "and began no round");
}

/// A fatal pre-spawn error a relaunch could clear spawns no child: the supervisor backs off
/// and the next round runs the pass again.
#[tokio::test]
async fn a_fatal_pre_spawn_error_that_a_relaunch_could_clear_spawns_nothing_and_backs_off() {
    let step = Scripted::new(|_| Err(fatal(true)));
    let mut rig = Rig::with(json!({}), pre_spawn_step(step.clone()), Vec::new());
    let (statuses, collector) = Statuses::collect(&rig.supervisor);
    supervise(
        &mut rig.supervisor,
        wait_until(SPAWN_WAIT, || step.calls() >= 2 || statuses.starts() >= 1),
    )
    .await;
    collector.abort();
    assert_eq!(
        statuses.starts(),
        0,
        "no child was spawned: {:?}",
        statuses.list()
    );
    assert!(
        statuses.backoff_before_first_start(),
        "the supervisor backed off: {:?}",
        statuses.list()
    );
    assert!(
        step.calls() >= 2,
        "the next round ran the pass again: {} calls",
        step.calls()
    );
}

/// A fatal pre-spawn error no relaunch can clear refuses the backend with the family's name
/// and spawns no child.
#[tokio::test]
async fn a_fatal_pre_spawn_error_a_relaunch_cannot_clear_refuses_the_backend() {
    let reason = pre_spawn_refusal_reason(|_| Err(fatal(false))).await;
    assert_eq!(reason.as_deref(), Some(FAMILY));
}

/// A refused pre-spawn step refuses the backend with its public reason and spawns no child.
#[tokio::test]
async fn a_refused_pre_spawn_step_shows_its_public_reason() {
    let reason = pre_spawn_refusal_reason(|_| {
        Err(HookError::Refused {
            message: "the private cause".into(),
            public_reason: PublicRefusal("the public reason".into()),
        })
    })
    .await;
    assert_eq!(reason.as_deref(), Some("the public reason"));
}

/// Returns the reason after checking that a pre-spawn refusal did not spawn a child.
async fn pre_spawn_refusal_reason(
    answer: fn(usize) -> Result<StepOutput, HookError>,
) -> Option<String> {
    let step = Scripted::new(answer);
    let mut rig = Rig::with(json!({}), pre_spawn_step(step.clone()), Vec::new());
    let (statuses, collector) = Statuses::collect(&rig.supervisor);
    let (exit, ()) = supervise_to_exit(&mut rig.supervisor, async {
        wait_until(SPAWN_WAIT, || {
            statuses.refused().is_some() || statuses.starts() >= 1
        })
        .await;
    })
    .await;
    collector.abort();
    assert_eq!(
        exit,
        SupervisorExit::Refused,
        "the supervisor refused: {:?}",
        statuses.list()
    );
    assert_eq!(statuses.starts(), 0, "no child was spawned");
    statuses.refused()
}

/// An ordinary pre-spawn failure is a failed slot: every worker slot still runs, readiness
/// names the slot and stays closed, the family is degraded, and the worker is kept.
#[tokio::test]
async fn a_failed_pre_spawn_step_keeps_readiness_closed() {
    let step = Scripted::new(|_| {
        Err(HookError::Ordinary {
            message: "probe".into(),
        })
    });
    let run = run_with_failing_pre_spawn(step).await;
    let home = run.home.path();
    assert!(phases_ran(home, 1), "spawn 1 ran its five phases");
    assert!(run.reached, "spawn 1 called the readiness op");
    assert_eq!(
        spawn_ops(home, 1),
        ORDER_OPS,
        "every slot of the worker order still ran"
    );
    assert_eq!(
        failed_steps(home, 1),
        Some(json!([RecoverySlot::PendingInteractionExpire.name()])),
        "readiness names the failed pre-spawn slot"
    );
    assert!(run.pending, "the row stays pending after the order");
    assert!(
        run.ctx.degraded().contains(FAMILY),
        "the ordinary failure degrades the family"
    );
    assert_eq!(
        run.statuses.starts(),
        1,
        "the supervisor reports one worker start: {:?}",
        run.statuses.list()
    );
    assert_eq!(
        op_pids(home).len(),
        1,
        "an ordinary failure does not respawn the worker"
    );
}

/// A pre-spawn step that returns an output other than `Done` is a failed slot.
#[tokio::test]
async fn a_wrong_pre_spawn_output_is_a_failed_slot() {
    let step = Scripted::new(|_| Ok(StepOutput::Drain(empty_drain())));
    let run = run_with_failing_pre_spawn(step).await;
    let home = run.home.path();
    assert!(phases_ran(home, 1), "spawn 1 ran its five phases");
    assert!(run.reached, "spawn 1 called the readiness op");
    assert_eq!(
        spawn_ops(home, 1),
        ORDER_OPS,
        "every slot of the worker order still ran"
    );
    assert_eq!(
        failed_steps(home, 1),
        Some(json!([RecoverySlot::PendingInteractionExpire.name()])),
        "readiness names the failed pre-spawn slot"
    );
    assert!(run.pending, "the row stays pending after the order");
}

/// A round retried after a fatal pre-spawn error reuses the spawn number and starts with no
/// failure, so its readiness opens.
#[tokio::test]
async fn a_retried_round_after_a_fatal_pre_spawn_error_starts_with_no_failure() {
    let step = Scripted::new(|call| {
        if call == 0 {
            Err(fatal(true))
        } else {
            Ok(StepOutput::Done)
        }
    });
    let mut rig = Rig::with(json!({}), pre_spawn_step(step.clone()), Vec::new());
    let home = rig.home.path().to_path_buf();
    let (statuses, collector) = Statuses::collect(&rig.supervisor);
    let ready = supervise(
        &mut rig.supervisor,
        wait_until(SPAWN_WAIT, || {
            op_call(&home, 1, READY).is_some() && !recovery_pending()
        }),
    )
    .await;
    collector.abort();
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert!(
        statuses.backoff_before_first_start(),
        "the first round spawned nothing and backed off: {:?}",
        statuses.list()
    );
    assert_eq!(step.calls(), 2, "the second round ran the pass again");
    assert_eq!(rig.driver.round().n, 1, "the second round reused spawn 1");
    assert_eq!(
        failed_steps(&home, 1),
        Some(json!([])),
        "the retried round carries no failure"
    );
    assert!(ready, "the retried round's order marks the row ready");
}

// Jobs gated on recovery slots.

const FEEDBACK: &str = "recovery.feedback_orphan_mark";
const DREAM: &str = "recovery.memory_dream_reconcile";
/// The synthetic gated job's name in its log line.
const GATED_JOB: &str = "probe gated job";
/// How long a test watches, after the readiness op, for a gated job that must not start.
const NO_START_WATCH: Duration = Duration::from_secs(1);

/// What a synthetic gated job did once its wait returned.
#[derive(Clone, Debug, PartialEq, Eq)]
enum JobOutcome {
    /// It started; the ops spawn 1 had recorded by then.
    Started(Vec<String>),
    /// It did not start: the prerequisite that did not succeed, and the line it logged.
    NotStarted(RecoverySlot, String),
}

/// Spawns a synthetic job that awaits `wait_satisfied(prerequisites)` and records what it did.
fn gated_job(
    progress: &RecoveryProgress,
    prerequisites: &'static [RecoverySlot],
    home: &Path,
) -> Arc<Mutex<Option<JobOutcome>>> {
    let outcome = Arc::new(Mutex::new(None));
    let sink = outcome.clone();
    let progress = progress.clone();
    let home = home.to_path_buf();
    tokio::spawn(async move {
        let done = match progress.wait_satisfied(prerequisites).await {
            Ok(_) => JobOutcome::Started(spawn_ops(&home, 1)),
            Err(unsatisfied) => {
                let line = format!(
                    "recovery prerequisite {} did not succeed; {GATED_JOB} not started",
                    unsatisfied.slot.name()
                );
                tracing::warn!(target: "gobby.lifecycle", "{line}");
                JobOutcome::NotStarted(unsatisfied.slot, line)
            }
        };
        *lock(&sink) = Some(done);
    });
    outcome
}

/// Supervises until spawn 1 called the readiness op, then watches `extra` more.
async fn supervise_past_readiness(rig: &mut Rig, extra: Duration) -> bool {
    let home = rig.home.path().to_path_buf();
    supervise(&mut rig.supervisor, async {
        let reached = wait_until(SPAWN_WAIT, || op_call(&home, 1, READY).is_some()).await;
        if reached {
            tokio::time::sleep(extra).await;
        }
        reached
    })
    .await
}

/// A job gated on the feedback and dream slots starts once both succeeded.
#[tokio::test]
async fn a_job_gated_on_the_dream_and_feedback_steps_starts_after_both() {
    let mut rig = Rig::rust(json!({}));
    let home = rig.home.path().to_path_buf();
    let job = gated_job(
        &rig.progress,
        &[
            RecoverySlot::FeedbackOrphanMark,
            RecoverySlot::MemoryDreamReconcile,
        ],
        &home,
    );
    let reached = supervise_past_readiness(&mut rig, NO_START_WATCH).await;
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert!(reached, "spawn 1 called the readiness op");
    let outcome = lock(&job).clone();
    let started_after = match &outcome {
        Some(JobOutcome::Started(ops)) => Some(ops.clone()),
        _ => None,
    };
    assert!(
        started_after.is_some(),
        "the job started once both steps succeeded: {outcome:?}"
    );
    let ops = started_after.unwrap_or_default();
    assert!(
        ops.iter().any(|op| op == FEEDBACK) && ops.iter().any(|op| op == DREAM),
        "the job started after the fixture recorded both steps: {ops:?}"
    );
}

/// A job gated on a slot that failed is released when the order passes it, and does not start.
#[tokio::test]
async fn a_job_gated_on_a_failed_slot_does_not_start_case() {
    let mut rig = Rig::rust(json!({(DREAM): {"op_failed": "probe dream failure"}}));
    let home = rig.home.path().to_path_buf();
    let job = gated_job(
        &rig.progress,
        &[
            RecoverySlot::FeedbackOrphanMark,
            RecoverySlot::MemoryDreamReconcile,
        ],
        &home,
    );
    let (reached, warnings) = capturing(supervise_past_readiness(&mut rig, NO_START_WATCH)).await;
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert!(reached, "spawn 1 called the readiness op");
    assert_eq!(
        failed_steps(&home, 1),
        Some(json!(["memory_dream_reconcile"])),
        "readiness names the failed dream slot"
    );
    assert_eq!(
        lock(&job).clone(),
        Some(JobOutcome::NotStarted(
            RecoverySlot::MemoryDreamReconcile,
            format!(
                "recovery prerequisite memory_dream_reconcile did not succeed; {GATED_JOB} not \
                 started"
            ),
        )),
        "the released job names the failed slot and does not start"
    );
    let logged = format!(
        "recovery prerequisite memory_dream_reconcile did not succeed; {GATED_JOB} not started"
    );
    assert!(
        warnings.contains(&logged),
        "the job logs its line at warn: {warnings:?}"
    );
}

/// A job gated on a slot the driver withholds, publishing it with no call, does not start: the
/// cron slot, after this spawn's agent run reconciliation failed. Every slot of the merged order
/// has an op or no work, so no reserved slot stays unpublished.
#[tokio::test]
async fn a_job_gated_on_a_withheld_slot_does_not_start() {
    let mut rig = Rig::rust(json!({(AGENT_RUN): {"op_failed": "probe agent run failure"}}));
    let home = rig.home.path().to_path_buf();
    let job = gated_job(&rig.progress, &[RecoverySlot::CronScheduler], &home);
    let (reached, warnings) = capturing(supervise_past_readiness(&mut rig, NO_START_WATCH)).await;
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert!(reached, "spawn 1 called the readiness op");
    assert_eq!(
        lock(&job).clone(),
        Some(JobOutcome::NotStarted(
            RecoverySlot::CronScheduler,
            format!(
                "recovery prerequisite cron_scheduler did not succeed; {GATED_JOB} not started"
            ),
        )),
        "the released job names the withheld slot and does not start"
    );
    let logged =
        format!("recovery prerequisite cron_scheduler did not succeed; {GATED_JOB} not started");
    assert!(
        warnings.contains(&logged),
        "the job logs its line at warn: {warnings:?}"
    );
}

// Once-per-process steps and recovery completion over real workers.

/// Each completed attempt's progress, in the order the attempts completed.
#[derive(Clone, Default)]
struct CompletedAttempts(Arc<Mutex<Vec<Reached>>>);

impl CompletedAttempts {
    fn collect(progress: &RecoveryProgress) -> (Self, JoinHandle<()>) {
        let attempts = Self::default();
        let sink = attempts.clone();
        let mut reached = progress.subscribe();
        let collector = tokio::spawn(async move {
            loop {
                let current = reached.borrow_and_update().clone();
                if current.complete {
                    let mut taken = lock(&sink.0);
                    if !matches!(taken.last(), Some(last) if last.spawn == current.spawn) {
                        taken.push(current);
                    }
                }
                if reached.changed().await.is_err() {
                    return;
                }
            }
        });
        (attempts, collector)
    }

    fn list(&self) -> Vec<Reached> {
        lock(&self.0).clone()
    }
}

/// The registrations with `step` as the one once-per-process step, in `slot`.
fn once_step(slot: RecoverySlot, step: Arc<dyn NativeRecoveryStep>) -> Vec<Registration> {
    let registry = RecoveryRegistry::default();
    registry
        .register(FAMILY, slot, StepTiming::OncePerProcess, step)
        .expect("the slot takes a once-per-process registration");
    registry.freeze()
}

/// A once-per-process step whose first output is the wrong variant fails its slot, runs again on
/// the next spawn, and once it succeeded is skipped, counting as succeeded. Each of the first
/// two workers exits after its readiness op; the slot is outside the barrier, so the failure
/// does not replace the worker.
#[tokio::test]
async fn a_wrong_output_once_per_process_step_runs_again_then_is_remembered() {
    for slot in [
        RecoverySlot::PendingInteractionExpire,
        RecoverySlot::SandboxReaping,
    ] {
        let step = Scripted::new(|call| {
            if call == 0 {
                Ok(StepOutput::Drain(empty_drain()))
            } else {
                Ok(StepOutput::Done)
            }
        });
        let mut rig = Rig::with(
            json!({"by_spawn": {"1": {"exit_after": READY}, "2": {"exit_after": READY}}}),
            once_step(slot, step.clone()),
            Vec::new(),
        );
        let home = rig.home.path().to_path_buf();
        let (attempts, collector) = CompletedAttempts::collect(&rig.progress);
        let three = supervise(
            &mut rig.supervisor,
            wait_until(SPAWN_WAIT, || attempts.list().len() >= 3),
        )
        .await;
        collector.abort();
        assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
        assert!(three, "three attempts completed with the step in {slot:?}");
        let list = attempts.list();
        let held = |at: usize| {
            list.get(at).map(|reached| {
                (
                    reached.failed.contains(&slot),
                    reached.succeeded.contains(&slot),
                )
            })
        };
        assert_eq!(
            held(0),
            Some((true, false)),
            "spawn 1's wrong output failed the {slot:?} slot"
        );
        assert_eq!(
            failed_steps(&home, 1),
            Some(json!([slot.name()])),
            "spawn 1's readiness names the {slot:?} slot"
        );
        assert_eq!(
            held(1),
            Some((false, true)),
            "spawn 2's run of the {slot:?} step succeeded"
        );
        assert_eq!(failed_steps(&home, 2), Some(json!([])));
        assert_eq!(
            held(2),
            Some((false, true)),
            "spawn 3's skipped {slot:?} step counts as succeeded"
        );
        assert_eq!(
            step.calls(),
            2,
            "the {slot:?} step ran on spawns 1 and 2 and was remembered after its success"
        );
    }
}

#[tokio::test]
async fn restartable_completion_failure_does_not_replay_earlier_hook() {
    #[derive(Default)]
    struct RelaunchOnce(AtomicUsize);

    impl RouteFamily<FrontDoorState> for RelaunchOnce {
        fn name(&self) -> &'static str {
            "probe-completion-relaunch"
        }

        fn prefixes(&self) -> &'static [&'static str] {
            &[]
        }

        fn router(&self) -> Router<FrontDoorState> {
            Router::new()
        }

        fn start_rank(&self) -> u8 {
            u8::MAX
        }

        fn recovery_complete<'a>(
            &'a self,
            _ctx: &'a FamilyContext,
        ) -> BoxFut<'a, std::result::Result<(), HookError>> {
            let prior = self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { if prior == 0 { Err(fatal(true)) } else { Ok(()) } })
        }
    }

    let (completions, mut entries) = Completions::entry();
    let relaunch = Box::leak(Box::new(RelaunchOnce::default()));
    entries.insert(
        0,
        ActivationEntry {
            family: relaunch,
            backend: RouteBackend::Native,
        },
    );
    let mut rig = Rig::with(json!({}), Vec::new(), entries);
    completions.bind(&rig.progress);
    let home = rig.home.path();
    let exchange = rig.supervisor.exchange_watch();
    let attached = supervise(&mut rig.supervisor, async {
        wait_until(SPAWN_WAIT, || {
            exchange
                .borrow()
                .as_ref()
                .is_some_and(|worker| worker.generation() == 2)
        })
        .await
    })
    .await;

    assert!(
        attached,
        "the restartable completion failure must respawn the worker"
    );
    assert_eq!(failed_steps(home, 1), Some(json!([])));
    assert_eq!(failed_steps(home, 2), Some(json!([])));
    assert_eq!(relaunch.0.load(Ordering::SeqCst), 2);
    assert_eq!(completions.spawns(), [1]);
}

/// A first order whose barrier is incomplete sends no recovery completion; its replacement's
/// complete order sends it once, and a third clean order in the same lease lifetime sends none.
#[tokio::test]
async fn an_incomplete_first_order_then_a_complete_one_sends_recovery_complete_once() {
    let lookup_failed = json!({
        "settled": false,
        "session_recovery_safe": false,
        "excluded_session_ids": [],
        "queued_run_ids": [],
        "queued_session_ids": [],
    });
    let (completions, entries) = Completions::entry();
    let mut rig = Rig::with(
        json!({"by_spawn": {
            "1": {(CLASSIFY): {"reply": lookup_failed}},
            "2": {"exit_after": READY},
        }}),
        Vec::new(),
        entries,
    );
    completions.bind(&rig.progress);
    let home = rig.home.path().to_path_buf();
    let (statuses, status_collector) = Statuses::collect(&rig.supervisor);
    let (attempts, collector) = CompletedAttempts::collect(&rig.progress);
    let (three, extra) = supervise(&mut rig.supervisor, async {
        let three = wait_until(SPAWN_WAIT, || attempts.list().len() >= 3).await;
        // Spawn 3's order may still be running: watch for a completion it must not send.
        let extra = three && wait_until(NO_START_WATCH, || completions.spawns().len() > 1).await;
        (three, extra)
    })
    .await;
    collector.abort();
    status_collector.abort();
    assert!(phases_ran(&home, 1), "spawn 1 ran its five phases");
    assert!(three, "three attempts completed");
    assert_eq!(
        failed_steps(&home, 1),
        Some(json!([
            "hook_barrier_classification",
            "periodic_monitor_not_admittable"
        ])),
        "spawn 1's barrier is incomplete"
    );
    let first = spawn_pid(&home, 1).expect("spawn 1 recorded its pid");
    let second = spawn_pid(&home, 2).expect("a replacement worker ran");
    assert!(
        statuses.backoff_between(first, second),
        "the supervisor replaced spawn 1 after its order: {:?}",
        statuses.list()
    );
    assert_eq!(failed_steps(&home, 2), Some(json!([])));
    assert_eq!(failed_steps(&home, 3), Some(json!([])));
    let spawns: Vec<u64> = attempts
        .list()
        .iter()
        .map(|reached| reached.spawn)
        .collect();
    let sent = completions.spawns();
    assert!(
        spawns.first().is_some_and(|first| !sent.contains(first)),
        "spawn 1's incomplete order sent no completion: attempts {spawns:?}, sent {sent:?}"
    );
    assert_eq!(
        sent,
        spawns.get(1).copied().into_iter().collect::<Vec<u64>>(),
        "only spawn 2's complete order sent the completion: attempts {spawns:?}"
    );
    assert!(
        !extra,
        "spawn 3's clean order sent no completion: sent {sent:?}"
    );
}

#[derive(Default)]
struct HeldPreSpawn {
    entered: Notify,
}

impl NativeRecoveryStep for HeldPreSpawn {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async {
            self.entered.notify_one();
            std::future::pending().await
        })
    }
}

#[tokio::test]
async fn pre_spawn_pass_aborts_on_exit_intent() {
    let step = Arc::new(HeldPreSpawn::default());
    let mut rig = Rig::with(json!({}), pre_spawn_step(step.clone()), Vec::new());
    let control = rig.supervisor.stop_control();
    let (_shutdown, stopped) = watch::channel(false);
    let lifetime = rig.supervisor.run(stopped);
    tokio::pin!(lifetime);
    tokio::select! {
        hit = timeout(Duration::from_secs(5), step.entered.notified()) => assert!(hit.is_ok(), "the pre-spawn step entered"),
        exit = &mut lifetime => panic!("the pass ended before entering its native step: {exit:?}"),
    }
    let request = crate::lifecycle::stop::control::StopRequest {
        intent: crate::lifecycle::stop::control::StopIntent::Stop,
        drain_terminals: false,
        source: "test",
        marker: None,
    };
    let reservation = control
        .begin(tokio::time::Instant::now())
        .expect("the stop is unreserved");
    assert!(reservation.hand_off(request).is_ok());
    let result = timeout(Duration::from_millis(500), &mut lifetime).await;
    assert!(
        matches!(result, Ok(Ok(SupervisorExit::Stopped))),
        "the stop must end the pre-spawn pass: {result:?}"
    );
    assert!(
        spawn_pid(rig.home.path(), 1).is_none(),
        "a cancelled pass spawns nothing"
    );
}
