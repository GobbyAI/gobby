//! A real supervisor drives the recovery order: only in Rust mode, after the five initialize
//! phases, with the start's restart horizon, again on every respawn, and with the startup row
//! pending from the start of each attempt and through each backoff.
//!
//! The backend is the fixture worker `tests/fixtures/recovery_worker.py`, which serves the real
//! worker facade with a synthetic create and synthetic recovery ops and records each phase and
//! op call under the home. The startup row is the process's shared row; nextest runs each test
//! in its own process, so no test sees another's row.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use gobby_core::bootstrap::RunMode;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::recovery_step::{
    NativeRecoveryStep, RecoveryProgress, RecoveryRegistry, RecoverySlot, Registration, StepInput,
    StepOutput, StepTiming,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::RECOVERY_ORDER;
use super::driver::RecoveryDriver;
use crate::lifecycle::backend::{BackendConfig, BackendStatus, BackendSupervisor};
use crate::lifecycle::pid_file::{Role, claim_pid_file};
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::startup::progress::shared;

const DRAIN: &str = "recovery.hook_inbox_drain";
const CLASSIFY: &str = "recovery.hook_barrier_classification";
const READY: &str = "recovery.restart_recovery_ready";
const SESSION: &str = "recovery.restart_session_reconciliation";
const HANDOFF: &str = "recovery.dead_handoff_resume";
const WAKE: &str = "recovery.wake_replay_open";
/// The worker ops of the order at this head, in order.
const ORDER_OPS: [&str; 6] = [DRAIN, CLASSIFY, SESSION, HANDOFF, WAKE, READY];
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

/// A driver over the compiled order with `native` registrations.
fn driver(
    ctx: &FamilyContext,
    progress: &RecoveryProgress,
    native: Vec<Registration>,
) -> RecoveryDriver {
    RecoveryDriver::new(
        RECOVERY_ORDER,
        native,
        Vec::new(),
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

/// One Rust-mode supervisor over the fixture worker, with no native step.
struct Rig {
    home: tempfile::TempDir,
    ctx: FamilyContext,
    supervisor: BackendSupervisor,
}

impl Rig {
    fn rust(script: Value) -> Self {
        let home = tempfile::tempdir().expect("a temporary home");
        let ctx = FamilyContext::unconfigured();
        let progress = RecoveryProgress::new();
        let config = fixture_config(home.path(), &script);
        let driver = Arc::new(driver(&ctx, &progress, Vec::new()));
        let supervisor = supervisor(home.path(), config, RunnerMode::Rust, driver);
        Self {
            home,
            ctx,
            supervisor,
        }
    }
}

/// Runs the supervisor's lifetime until `observe` returns, then stops it and returns what was
/// observed. The lifetime must end cleanly.
async fn supervise<T>(supervisor: &mut BackendSupervisor, observe: impl Future<Output = T>) -> T {
    let (stop, stop_rx) = watch::channel(false);
    let observed = async {
        let value = observe.await;
        let _ = stop.send(true);
        value
    };
    let (exit, value) = tokio::join!(supervisor.run(stop_rx), observed);
    exit.expect("the supervisor's lifetime ends cleanly");
    value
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

/// A native step that counts its runs.
#[derive(Default)]
struct Counting {
    calls: AtomicUsize,
}

impl NativeRecoveryStep for Counting {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(StepOutput::Done) })
    }
}

/// A Python-mode supervisor with a driver installed runs no recovery step: neither its native
/// pre-spawn step nor its native slotted step, across three spawns, and the row is untouched.
#[tokio::test]
async fn python_mode_runs_no_recovery_step() {
    let home = tempfile::tempdir().expect("a temporary home");
    let registry = RecoveryRegistry::default();
    let pre_spawn = Arc::new(Counting::default());
    let slotted = Arc::new(Counting::default());
    registry
        .register(
            FAMILY,
            RecoverySlot::PendingInteractionExpire,
            StepTiming::EveryStart,
            pre_spawn.clone(),
        )
        .expect("the pre-spawn slot takes one registration");
    registry
        .register(
            FAMILY,
            RecoverySlot::FeedbackOrphanMark,
            StepTiming::EveryStart,
            slotted.clone(),
        )
        .expect("the slotted slot takes one registration");
    let ctx = FamilyContext::unconfigured();
    let progress = RecoveryProgress::new();
    let driver = Arc::new(driver(&ctx, &progress, registry.freeze()));
    let mut config =
        BackendConfig::from_command_json(home.path(), Some(r#"["/bin/sh","-c","exit 0"]"#))
            .expect("backend config");
    config.drain_timeout = Duration::from_secs(1);
    let mut supervisor = supervisor(home.path(), config, RunnerMode::Python, driver.clone());
    // A Python-mode supervisor must leave a ready row ready.
    shared().mark_recovery_ready();
    let (statuses, collector) = Statuses::collect(&supervisor);
    let three_spawns = supervise(
        &mut supervisor,
        wait_until(SPAWN_WAIT, || statuses.starts() >= 3),
    )
    .await;
    collector.abort();
    assert!(
        three_spawns,
        "the Python-mode supervisor spawned three children"
    );
    assert_eq!(
        pre_spawn.calls.load(Ordering::SeqCst),
        0,
        "no pre-spawn step ran"
    );
    assert_eq!(
        slotted.calls.load(Ordering::SeqCst),
        0,
        "no slotted step ran"
    );
    assert!(!recovery_pending(), "the row's readiness is untouched");
    assert_eq!(driver.round().n, 0, "no round began");
    assert_eq!(progress.current().spawn, 0, "no attempt began");
}

/// A Rust-mode supervisor runs the order's three worker ops after the five phases.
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
    let expected: Vec<String> = PHASES
        .iter()
        .chain(&ORDER_OPS)
        .map(|name| (*name).to_owned())
        .collect();
    assert_eq!(
        spawn_sequence(&home, 1),
        expected,
        "the order's ops follow the runtime_services phase"
    );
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
        [DRAIN, SESSION, HANDOFF, READY],
        "spawn 1 skips the classification and withholds the wake after the failed drain, and \
         still reaches readiness"
    );
    assert_eq!(failed_steps(&home, 1), Some(json!(["hook_inbox_drain"])));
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
        Some(json!(["hook_barrier_classification"])),
        "spawn 1's readiness names the classification"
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
