//! The backend's lease work: the periodic driver started once per lease in Rust mode, the
//! exchange driver created and attached at each generation's `Ready` arm, the current-client
//! watch, the supervise loop's Retire arm, and the bounded ends of both drivers. Python mode
//! starts neither. The recovery order's three no-work slots succeed.
//!
//! The real-supervisor tests run the fixture worker `tests/fixtures/periodic_recovery_worker.py`:
//! the recovery fixture worker with the three `periodic.*` ops added, so every periodic frame
//! the daemon writes is recorded under the home. Each lease's registry is synthetic: one native
//! group whose step counts its runs, and op groups named for the slot that gates them. The
//! startup row is the process's shared row; nextest runs each test in its own process.

#[path = "periodic_tests/code_index_registration.rs"]
mod code_index_registration;
#[path = "periodic_tests/cron_ownership.rs"]
mod cron_ownership;
#[path = "periodic_tests/dream_retention.rs"]
mod dream_retention;
#[path = "periodic_tests/memory_background.rs"]
mod memory_background;
#[path = "periodic_tests/node_remote_reconcile.rs"]
mod node_remote_reconcile;
#[path = "periodic_tests/skills_retention.rs"]
mod skills_retention;
#[path = "periodic_tests/tool_result_cleanup.rs"]
mod tool_result_cleanup;
#[path = "periodic_tests/unhealthy_runs.rs"]
mod unhealthy_runs;
#[path = "periodic_tests/workflow_audit_retention.rs"]
mod workflow_audit_retention;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
use gobby_core::startup_step::StepOutcome;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::t1_join_end;
use crate::lifecycle::backend::{BackendConfig, BackendStatus, BackendSupervisor, SupervisorExit};
use crate::lifecycle::pid_file::{Role, claim_pid_file};
use crate::lifecycle::recovery::RECOVERY_ORDER;
use crate::lifecycle::recovery::cron::CRON_RECONCILE_OP;
use crate::lifecycle::recovery::driver::{HorizonRule, RecoveryDriver, RecoveryRow, Round};
use crate::lifecycle::stop::budget::{StopBudget, T2_LEASE, T3_GUARD, T4_SERVICES};
use crate::lifecycle::test_channel::ScriptedChannel;
use crate::lifecycle::worker_channel::WorkerLink;
use crate::lifecycle::worker_exchange::{ExchangeError, LendFuture, Request, Retire, lend};
use crate::lifecycle::worker_handshake::{
    ProtocolViolation, RunnerMode, WORKER_PROTOCOL_VERSION, WorkerCallError, WorkerSession,
};
use crate::lifecycle::worker_ops::OpError;
use crate::periodic::natives::{NATIVE_STEPS, NativeContext, NativeEntry};
use crate::periodic::runtime_rotation::ROTATION_STEP;
use crate::periodic::{
    AdmissionDeps, Cadence, GroupOrigin, GroupSpec, NativeFuture, NativeOutcome, NativeStep,
    NativeStop, Registry, SegmentSpec, Statuses,
};
use crate::startup::progress::shared;
use gobby_core::family::lifecycle::SpawnKind;

const DRAIN: &str = "recovery.hook_inbox_drain";
const CLASSIFY: &str = "recovery.hook_barrier_classification";
const READY: &str = "recovery.restart_recovery_ready";
const MONITOR: &str = "recovery.agent_lifecycle_monitor";
const PIPELINE: &str = "recovery.pipeline_recovery";
const SCHEDULE: &str = "periodic.schedule";
const START: &str = "periodic.start";
/// The synthetic native-only group and its counting step.
const NATIVE_GROUP: &str = "probe-native";
const NATIVE_STEP: &str = "probe-native-step";
/// Two op groups no slot gates.
const FREE_A: &str = "probe-free-a";
const FREE_B: &str = "probe-free-b";
/// The synthetic family the recovery probes register under.
const FAMILY: &str = "probe_family";
/// The four slots whose failure withholds the op groups they gate.
const PREREQUISITES: [RecoverySlot; 4] = [
    RecoverySlot::CronScheduler,
    RecoverySlot::AgentLifecycleMonitor,
    RecoverySlot::SystemAutomationStart,
    RecoverySlot::CoreServices,
];
/// Every lease here admits on a hub.
const HUB: AdmissionDeps = AdmissionDeps { hub: true };
/// The bind instant every driver here is built with.
const BIND_MS: i64 = 1_000;
/// The longest a test waits for the fixture to reach a point: the harness's readiness ceiling,
/// because a loaded machine can take most of a minute to boot each fixture worker.
const SPAWN_WAIT: Duration = Duration::from_secs(300);
/// Once a spawn's readiness op ran, how long its admission and first group starts may take.
const ADMIT_WAIT: Duration = Duration::from_secs(15);
/// How long a test watches for something that must not happen.
const QUIET: Duration = Duration::from_secs(3);
const POLL_EVERY: Duration = Duration::from_millis(50);
/// The drain and lease-loss bounds of the lease work's end.
const DRAIN_BOUND: Duration = Duration::from_secs(35);
const LEASE_LOSS_BOUND: Duration = Duration::from_secs(5);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The op groups gated on `slot`: two of them, so a withhold that misses any group of the slot
/// is caught.
fn gated(slot: RecoverySlot) -> BTreeSet<String> {
    ["a", "b"]
        .into_iter()
        .map(|part| format!("probe-{}-{part}", slot.name()))
        .collect()
}

fn python_group(name: &str, slots: Vec<RecoverySlot>) -> GroupSpec {
    GroupSpec {
        group: name.to_owned(),
        origin: GroupOrigin::WorkerRow,
        segments: vec![SegmentSpec::Python {
            steps: vec![format!("{name}-step")],
        }],
        slots,
        node_slots: None,
        hub_only: false,
        iteration_timeout: None,
        cadence: Cadence {
            first_run: Duration::ZERO,
            next: Duration::from_secs(3600),
        },
    }
}

/// A lease-owned native group: it runs under the lease lifetime, whatever its generations.
fn native_group() -> GroupSpec {
    GroupSpec {
        group: NATIVE_GROUP.to_owned(),
        origin: GroupOrigin::LeaseNative,
        segments: vec![SegmentSpec::Native {
            step: NATIVE_STEP.to_owned(),
            skip_rest_on_error: false,
            error_scope: "pass".to_owned(),
        }],
        slots: Vec::new(),
        node_slots: None,
        hub_only: false,
        iteration_timeout: None,
        cadence: Cadence {
            first_run: Duration::ZERO,
            next: Duration::from_secs(3600),
        },
    }
}

/// The native group and the two ungated op groups.
fn free_groups() -> Vec<GroupSpec> {
    vec![
        native_group(),
        python_group(FREE_A, Vec::new()),
        python_group(FREE_B, Vec::new()),
    ]
}

/// The native group, one ungated op group and two op groups per prerequisite slot.
fn gated_groups() -> Vec<GroupSpec> {
    let mut groups = vec![native_group(), python_group(FREE_A, Vec::new())];
    groups.extend(PREREQUISITES.iter().flat_map(|slot| {
        gated(*slot)
            .into_iter()
            .map(|name| python_group(&name, vec![*slot]))
    }));
    groups
}

/// The op groups of `groups`, by name.
fn op_groups(groups: &[GroupSpec]) -> Vec<String> {
    groups
        .iter()
        .filter(|group| group.origin == GroupOrigin::WorkerRow)
        .map(|group| group.group.clone())
        .collect()
}

/// Sets its flag when dropped: the native run that held it was ended.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// The synthetic native step. It counts its runs; a stubborn one never finishes and ignores
/// its stop signal, so only an abort ends it.
struct ProbeNative {
    runs: Arc<AtomicUsize>,
    stubborn: bool,
    ended: Arc<AtomicBool>,
}

impl NativeStep for ProbeNative {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if self.stubborn {
            let flag = DropFlag(Arc::clone(&self.ended));
            Box::pin(async move {
                let _flag = flag;
                std::future::pending::<NativeOutcome>().await
            })
        } else {
            Box::pin(async {
                NativeOutcome {
                    ok: true,
                    error: None,
                    next_delay: None,
                    count: None,
                }
            })
        }
    }
}

/// Builds each lease's registry over `groups` and counts what the leases did with it.
struct LeaseProbe {
    groups: Vec<GroupSpec>,
    stubborn: bool,
    builds: AtomicUsize,
    runs: Arc<AtomicUsize>,
    ended: Arc<AtomicBool>,
    registries: Mutex<Vec<Arc<Registry>>>,
}

impl LeaseProbe {
    fn new(groups: Vec<GroupSpec>) -> Arc<Self> {
        Self::with(groups, false)
    }

    fn with(groups: Vec<GroupSpec>, stubborn: bool) -> Arc<Self> {
        Arc::new(Self {
            groups,
            stubborn,
            builds: AtomicUsize::new(0),
            runs: Arc::default(),
            ended: Arc::default(),
            registries: Mutex::new(Vec::new()),
        })
    }

    /// The registry builder a supervisor takes.
    fn builder(self: &Arc<Self>) -> impl Fn() -> Arc<Registry> + Send + Sync + 'static {
        let probe = Arc::clone(self);
        move || probe.build()
    }

    fn build(&self) -> Arc<Registry> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        let registry = Arc::new(Registry::new(self.groups.clone()));
        registry
            .bind_native(
                NATIVE_STEP,
                Arc::new(ProbeNative {
                    runs: Arc::clone(&self.runs),
                    stubborn: self.stubborn,
                    ended: Arc::clone(&self.ended),
                }),
            )
            .expect("the native step binds before the lease's driver starts");
        lock(&self.registries).push(Arc::clone(&registry));
        registry
    }

    fn builds(&self) -> usize {
        self.builds.load(Ordering::SeqCst)
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }

    fn ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    /// The latest lease's group statuses.
    fn statuses(&self) -> Option<Statuses> {
        lock(&self.registries)
            .last()
            .map(|registry| registry.statuses())
    }
}

/// A backend config whose child is the periodic fixture worker on the checkout's interpreter.
fn fixture_config(home: &Path, script: &Value) -> BackendConfig {
    let repo_root = repo_root();
    let python = repo_root.join(".venv/bin/python");
    assert!(
        python.is_file(),
        "the backend periodic tests need the checkout's interpreter at {}",
        python.display()
    );
    let worker =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/periodic_recovery_worker.py");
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

/// A recovery driver over the compiled order with `native` registrations.
fn recovery_driver(native: Vec<Registration>) -> Arc<RecoveryDriver> {
    Arc::new(RecoveryDriver::new(
        RECOVERY_ORDER,
        native,
        Vec::new(),
        FamilyContext::unconfigured(),
        RecoveryProgress::new(),
        RunMode::Standalone,
        BIND_MS,
    ))
}

fn claim(home: &Path) -> crate::lifecycle::pid_file::PidFileClaim {
    claim_pid_file(&home.join("gobby.pid"), Role::Daemon)
        .expect("pid file is writable")
        .expect("fresh pid file is claimable")
}

/// A supervisor of `mode` over the fixture worker, whose leases build their registries
/// with `probe`.
fn fixture_supervisor(
    home: &Path,
    script: &Value,
    mode: RunnerMode,
    probe: &Arc<LeaseProbe>,
    native: Vec<Registration>,
) -> BackendSupervisor {
    BackendSupervisor::with_runner(None, claim(home), fixture_config(home, script), mode)
        .with_recovery(recovery_driver(native))
        .with_periodic(probe.builder(), HUB)
}

/// A supervisor of `mode` that is never run, for the lease work's own calls.
fn idle_supervisor(home: &Path, mode: RunnerMode, probe: &Arc<LeaseProbe>) -> BackendSupervisor {
    let config = BackendConfig::from_command_json(home, None).expect("the default config");
    BackendSupervisor::with_runner(None, claim(home), config, mode)
        .with_periodic(probe.builder(), HUB)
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

/// Every status the supervisor published, in order, each with the startup row's
/// `restart_recovery_pending` read as it was seen.
#[derive(Clone, Default)]
struct Published(Arc<Mutex<Vec<(BackendStatus, bool)>>>);

impl Published {
    fn collect(supervisor: &BackendSupervisor) -> (Self, JoinHandle<()>) {
        let published = Self::default();
        let sink = published.clone();
        let mut states = supervisor.subscribe();
        let collector = tokio::spawn(async move {
            loop {
                let status = states.borrow_and_update().clone();
                lock(&sink.0).push((status, recovery_pending()));
                if states.changed().await.is_err() {
                    return;
                }
            }
        });
        (published, collector)
    }

    fn list(&self) -> Vec<(BackendStatus, bool)> {
        lock(&self.0).clone()
    }

    fn starts(&self) -> usize {
        self.list()
            .iter()
            .filter(|(status, _)| matches!(status, BackendStatus::Starting { .. }))
            .count()
    }

    /// The pid of the latest worker the supervisor reported starting.
    fn current_pid(&self) -> Option<u32> {
        self.list()
            .iter()
            .rev()
            .find_map(|(status, _)| match status {
                BackendStatus::Starting { pid } => Some(*pid),
                _ => None,
            })
    }

    /// The backoffs published between the first and the second start, each with whether the
    /// row read pending when it was published.
    fn backoffs_between_starts(&self) -> Vec<bool> {
        let list = self.list();
        let starts: Vec<usize> = list
            .iter()
            .enumerate()
            .filter(|(_, (status, _))| matches!(status, BackendStatus::Starting { .. }))
            .map(|(at, _)| at)
            .collect();
        let (Some(first), Some(second)) = (starts.first(), starts.get(1)) else {
            return Vec::new();
        };
        list[*first..*second]
            .iter()
            .filter(|(status, _)| matches!(status, BackendStatus::Backoff { .. }))
            .map(|(_, pending)| *pending)
            .collect()
    }
}

/// Every value the current-client watch read, in order, as the generation of its client.
#[derive(Clone, Default)]
struct Clients(Arc<Mutex<Vec<Option<u64>>>>);

impl Clients {
    fn collect(supervisor: &BackendSupervisor) -> (Self, JoinHandle<()>) {
        let clients = Self::default();
        let sink = clients.clone();
        let mut current = supervisor.exchange_watch();
        let collector = tokio::spawn(async move {
            loop {
                let generation = current
                    .borrow_and_update()
                    .as_ref()
                    .map(|client| client.generation());
                lock(&sink.0).push(generation);
                if current.changed().await.is_err() {
                    return;
                }
            }
        });
        (clients, collector)
    }

    fn list(&self) -> Vec<Option<u64>> {
        lock(&self.0).clone()
    }

    /// The generations the watch published a client for.
    fn published(&self) -> BTreeSet<u64> {
        self.list().into_iter().flatten().collect()
    }

    /// The readings with each run of equal readings collapsed to one.
    fn transitions(&self) -> Vec<Option<u64>> {
        let mut transitions = self.list();
        transitions.dedup();
        transitions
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

/// The op calls of spawn `spawn`.
fn spawn_ops(home: &Path, spawn: u64) -> Vec<Value> {
    records(home)
        .into_iter()
        .filter(|record| record["spawn"] == json!(spawn) && record["kind"] == json!("op"))
        .collect()
}

/// Spawn `spawn`'s first call of `op`.
fn op_call(home: &Path, spawn: u64, op: &str) -> Option<Value> {
    spawn_ops(home, spawn)
        .into_iter()
        .find(|record| record["name"] == json!(op))
}

/// Spawn `spawn`'s `periodic.*` calls.
fn periodic_calls(home: &Path, spawn: u64) -> Vec<Value> {
    spawn_ops(home, spawn)
        .into_iter()
        .filter(|record| {
            record["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("periodic."))
        })
        .collect()
}

/// The groups spawn `spawn` was sent a `periodic.start` for.
fn started_groups(home: &Path, spawn: u64) -> BTreeSet<String> {
    spawn_ops(home, spawn)
        .into_iter()
        .filter(|record| record["name"] == json!(START))
        .filter_map(|record| record["params"]["group"].as_str().map(str::to_owned))
        .collect()
}

/// Whether any spawn after `spawn` recorded its boot.
fn booted_after(home: &Path, spawn: u64) -> bool {
    std::fs::read_to_string(home.join("boots.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|boot| boot["spawn"].as_u64().is_some_and(|seen| seen > spawn))
}

/// The pid spawn `spawn` recorded at its boot.
fn boot_pid(home: &Path, spawn: u64) -> Option<u32> {
    std::fs::read_to_string(home.join("boots.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|boot| boot["spawn"] == json!(spawn))
        .and_then(|boot| boot["pid"].as_u64())
        .and_then(|pid| u32::try_from(pid).ok())
}

/// Whether a process with `pid` is still alive.
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the pid exists and may be signalled; nothing is sent.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// The boots the fixture recorded, each as whether it was a marked worker.
fn boots(home: &Path) -> Vec<bool> {
    std::fs::read_to_string(home.join("boots.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|boot| boot["marked"].as_bool().unwrap_or(false))
        .collect()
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
    let deadline = Instant::now() + ceiling;
    loop {
        if probe() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(POLL_EVERY).await;
    }
}

/// Waits for spawn `spawn`'s readiness op: the positive control that the fixture booted and
/// the supervisor drove that spawn's order to its end.
async fn ready_ran(home: &Path, spawn: u64) -> bool {
    wait_until(SPAWN_WAIT, || op_call(home, spawn, READY).is_some()).await
}

/// A sequence lent to the exchange that ends ambiguously, so the exchange retires.
fn ambiguous_lend() -> Request<WorkerLink> {
    Request::Lend(lend(
        |_link: &mut WorkerLink, _session: &mut WorkerSession| -> LendFuture<'_> {
            Box::pin(async { Err(WorkerCallError::Protocol(ProtocolViolation::Malformed)) })
        },
    ))
}

/// A recovery probe that succeeds, or fails its slot when `fails`.
struct SlotProbe {
    fails: bool,
}

impl NativeRecoveryStep for SlotProbe {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        let fails = self.fails;
        Box::pin(async move {
            if fails {
                Err(HookError::Ordinary {
                    message: "probe".into(),
                })
            } else {
                Ok(StepOutput::Done)
            }
        })
    }
}

/// A recovery probe for each prerequisite slot; `failing` fails and the others succeed.
fn prerequisite_probes(failing: RecoverySlot) -> Vec<Registration> {
    let registry = RecoveryRegistry::default();
    for slot in PREREQUISITES {
        registry
            .register(
                FAMILY,
                slot,
                StepTiming::EveryStart,
                Arc::new(SlotProbe {
                    fails: slot == failing,
                }),
            )
            .expect("each slot takes one registration");
    }
    registry.freeze()
}

// T1's join end (J18).

#[test]
fn t1_join_ends_250_ms_past_a_cut_deadline_still_ahead() {
    let t0 = Instant::now();
    let budget = StopBudget::starting(t0);
    let deadline = t0 + Duration::from_millis(5250);
    let end = t1_join_end(&budget, deadline, t0 + Duration::from_secs(1));
    assert_eq!(end, t0 + Duration::from_millis(5500));
}

#[test]
fn t1_join_of_a_late_cut_ends_250_ms_past_the_call() {
    let t0 = Instant::now();
    let budget = StopBudget::starting(t0);
    let deadline = t0 + Duration::from_millis(5250);
    let end = t1_join_end(&budget, deadline, t0 + Duration::from_secs(20));
    assert_eq!(end, t0 + Duration::from_millis(20_250));
}

#[test]
fn t1_join_of_a_cut_near_the_teardown_is_capped_so_t2_to_t4_keep_their_time() {
    let t0 = Instant::now();
    let budget = StopBudget::starting(t0);
    let deadline = t0 + Duration::from_millis(5250);
    let end = t1_join_end(&budget, deadline, t0 + Duration::from_millis(29_100));
    assert_eq!(
        end,
        t0 + Duration::from_millis(29_250),
        "the join ends by teardown less T2, T3 and T4: t0 + 29.25 s"
    );
    assert_eq!(end, budget.teardown - (T2_LEASE + T3_GUARD + T4_SERVICES));
}

// The lease work's own calls.

#[tokio::test(start_paused = true)]
async fn rust_mode_starts_the_periodic_driver_once_per_lease() {
    let home = tempfile::tempdir().expect("a temporary home");
    let probe = LeaseProbe::new(free_groups());
    let supervisor = idle_supervisor(home.path(), RunnerMode::Rust, &probe);
    for lease in 1..=2usize {
        supervisor
            .start_lease_work()
            .await
            .expect("the lease work starts");
        let ran = wait_until(Duration::from_secs(1), || probe.runs() >= lease).await;
        assert_eq!(
            probe.builds(),
            lease,
            "lease {lease} builds its own registry once"
        );
        assert!(
            ran,
            "lease {lease}'s driver runs the native group at its start"
        );
        tokio::time::timeout(
            DRAIN_BOUND,
            supervisor.end_lease_work(Some(SupervisorExit::Stopped)),
        )
        .await
        .expect("the lease work ends within the drain bound");
    }
    assert_eq!(
        probe.runs(),
        2,
        "each lease runs its native group once at its start and not again within the hour"
    );
}

#[tokio::test(start_paused = true)]
async fn drain_joins_the_drivers_within_thirty_five_seconds() {
    let home = tempfile::tempdir().expect("a temporary home");
    let probe = LeaseProbe::with(free_groups(), true);
    let supervisor = idle_supervisor(home.path(), RunnerMode::Rust, &probe);
    supervisor
        .start_lease_work()
        .await
        .expect("the lease work starts");
    let running = wait_until(Duration::from_secs(1), || probe.runs() == 1).await;
    assert!(
        running,
        "the stubborn native step is running when the drain begins"
    );
    let began = Instant::now();
    tokio::time::timeout(
        DRAIN_BOUND + Duration::from_secs(1),
        supervisor.end_lease_work(Some(SupervisorExit::Stopped)),
    )
    .await
    .expect("the drain ends");
    assert!(
        began.elapsed() <= DRAIN_BOUND,
        "the drain joined within 35 s, took {:?}",
        began.elapsed()
    );
    assert!(probe.ended(), "the step that ignored its stop was aborted");
    assert!(
        supervisor.exchange_watch().borrow().is_none(),
        "no client is current after the lease work ends"
    );
}

#[tokio::test(start_paused = true)]
async fn lease_loss_joins_the_drivers_within_five_seconds() {
    let home = tempfile::tempdir().expect("a temporary home");
    let probe = LeaseProbe::with(free_groups(), true);
    let supervisor = idle_supervisor(home.path(), RunnerMode::Rust, &probe);
    supervisor
        .start_lease_work()
        .await
        .expect("the lease work starts");
    let running = wait_until(Duration::from_secs(1), || probe.runs() == 1).await;
    assert!(
        running,
        "the stubborn native step is running when the lease is lost"
    );
    let began = Instant::now();
    tokio::time::timeout(
        LEASE_LOSS_BOUND + Duration::from_secs(1),
        supervisor.end_lease_work(Some(SupervisorExit::LeaseLost)),
    )
    .await
    .expect("the lease-loss end returns");
    assert!(
        began.elapsed() <= LEASE_LOSS_BOUND,
        "the lease-loss end joined within 5 s, took {:?}",
        began.elapsed()
    );
    assert!(probe.ended(), "the running native step was aborted");
    assert!(
        supervisor.exchange_watch().borrow().is_none(),
        "no client is current after a lost lease"
    );
}

// The real supervisor over the fixture worker.

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_mode_builds_the_lease_registry_and_sends_the_periodic_schedule() {
    let probe = LeaseProbe::new(free_groups());
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let rust_home = tempfile::tempdir().expect("a temporary home");
    let mut rust = fixture_supervisor(
        rust_home.path(),
        &script,
        RunnerMode::Rust,
        &probe,
        Vec::new(),
    );
    let home = rust_home.path().to_path_buf();
    let (ready, admitted) = supervise(&mut rust, async {
        let ready = ready_ran(&home, 1).await;
        let admitted = wait_until(ADMIT_WAIT, || op_call(&home, 1, SCHEDULE).is_some()).await;
        (ready, admitted)
    })
    .await;
    assert!(ready, "the Rust-mode control's order ran");
    assert_eq!(
        probe.builds(),
        1,
        "the Rust-mode control builds its lease's registry"
    );
    assert!(admitted, "the Rust-mode control sends periodic.schedule");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stored_queue_size_reaches_the_attached_worker() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = LeaseProbe::new(free_groups());
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let mut supervisor = fixture_supervisor(
        tempdir.path(),
        &script,
        RunnerMode::Rust,
        &probe,
        Vec::new(),
    );
    assert_eq!(supervisor.queue_capacity().store(Some("6")), Ok(()));
    let mut exchange = supervisor.exchange_watch();
    let size = supervise(&mut supervisor, async {
        let attached = tokio::time::timeout(ADMIT_WAIT, exchange.wait_for(Option::is_some))
            .await
            .expect("a worker attaches")
            .expect("the supervisor runs");
        attached
            .as_ref()
            .map(|client| client.queue_capacity_for_test())
    })
    .await;
    assert_eq!(size, Some(6));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ready_arm_creates_an_exchange_driver_and_attaches_it() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = LeaseProbe::new(free_groups());
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let mut supervisor = fixture_supervisor(
        tempdir.path(),
        &script,
        RunnerMode::Rust,
        &probe,
        Vec::new(),
    );
    let (clients, client_collector) = Clients::collect(&supervisor);
    let home = tempdir.path().to_path_buf();
    let expected: BTreeSet<String> = op_groups(&probe.groups).into_iter().collect();
    let (ready, admitted) = supervise(&mut supervisor, async {
        let ready = ready_ran(&home, 1).await;
        let admitted = wait_until(ADMIT_WAIT, || started_groups(&home, 1) == expected).await;
        (ready, admitted)
    })
    .await;
    let generation = supervisor.issued_generations();
    client_collector.abort();
    assert!(ready, "spawn 1's order ran");
    assert_eq!(generation, 1, "one worker was spawned");
    assert!(
        clients.published().contains(&generation),
        "the Ready arm published the generation's client: {:?}",
        clients.list()
    );
    let schedule = op_call(&home, 1, SCHEDULE).expect("admission sent periodic.schedule");
    assert_eq!(schedule["params"]["generation"], json!(generation));
    assert_eq!(
        schedule["params"]["bound_natives"],
        json!([NATIVE_STEP]),
        "the schedule names the lease's bound native step"
    );
    assert!(
        admitted,
        "every built op group was started: {:?}",
        started_groups(&home, 1)
    );
    for call in spawn_ops(&home, 1)
        .into_iter()
        .filter(|record| record["name"] == json!(START))
    {
        let attempt = call["params"]["attempt"].as_str().unwrap_or_default();
        let group = call["params"]["group"].as_str().unwrap_or_default();
        assert_eq!(
            attempt,
            format!("{generation}:{group}:1"),
            "the first attempt id"
        );
    }
    assert!(probe.runs() >= 1, "the lease's native group ran");
}

/// What a supervisor whose spawn 1 ended on an incomplete barrier showed.
struct IncompleteRun {
    /// Whether spawn 1 called its readiness op, and spawn 2 after it.
    first: bool,
    second: bool,
    /// Spawn 1's `periodic.*` calls.
    first_periodic: Vec<Value>,
    /// Every reading of the current-client watch.
    clients: Clients,
    /// The native group's runs when spawn 2 booted.
    native_runs_before_spawn_two: usize,
    /// Whether spawn 2 started every built op group, and the groups it started.
    admitted: bool,
    second_started: BTreeSet<String>,
}

/// Every check of an [`IncompleteRun`]: the incomplete barrier attached nothing and sent no
/// periodic frame while the native group ran, and the replacement admitted every built group.
macro_rules! assert_incomplete_barrier_attached_nothing {
    ($run:expr, $cause:expr) => {{
        let run: &IncompleteRun = &$run;
        let cause: &str = $cause;
        assert!(
            run.first,
            "{cause}: spawn 1's order ran to its readiness op"
        );
        assert!(
            run.second,
            "{cause}: the incomplete barrier replaced the worker"
        );
        assert!(
            run.first_periodic.is_empty(),
            "{cause}: no periodic frame reached the generation with the incomplete barrier: {:?}",
            run.first_periodic
        );
        assert!(
            !run.clients.published().contains(&1),
            "{cause}: no exchange driver was attached for generation 1: {:?}",
            run.clients.list()
        );
        assert!(
            run.native_runs_before_spawn_two >= 1,
            "{cause}: the native group ran while the generation with the incomplete barrier lived"
        );
        assert!(
            run.clients.published().contains(&2),
            "{cause}: the replacement's client was published: {:?}",
            run.clients.list()
        );
        assert!(
            run.admitted,
            "{cause}: the replacement admitted every built op group: {:?}",
            run.second_started
        );
    }};
}

/// Runs a supervisor whose spawn 1 takes `spawn_one` and whose spawn 2 is clean.
async fn run_incomplete_barrier(spawn_one: Value) -> IncompleteRun {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = LeaseProbe::new(free_groups());
    let script = json!({
        "periodic_groups": [FREE_A, FREE_B],
        "by_spawn": { "1": spawn_one },
    });
    let mut supervisor = fixture_supervisor(
        tempdir.path(),
        &script,
        RunnerMode::Rust,
        &probe,
        Vec::new(),
    );
    let (clients, client_collector) = Clients::collect(&supervisor);
    let home = tempdir.path().to_path_buf();
    let expected: BTreeSet<String> = op_groups(&probe.groups).into_iter().collect();
    let native_runs_before_spawn_two = Arc::new(AtomicUsize::new(usize::MAX));
    let (first, second, admitted) = supervise(&mut supervisor, async {
        let first = ready_ran(&home, 1).await;
        let replaced = wait_until(SPAWN_WAIT, || booted_after(&home, 1)).await;
        native_runs_before_spawn_two.store(probe.runs(), Ordering::SeqCst);
        let second = replaced && ready_ran(&home, 2).await;
        let admitted = wait_until(ADMIT_WAIT, || started_groups(&home, 2) == expected).await;
        (first, second, admitted)
    })
    .await;
    client_collector.abort();
    IncompleteRun {
        first,
        second,
        first_periodic: periodic_calls(&home, 1),
        clients,
        native_runs_before_spawn_two: native_runs_before_spawn_two.load(Ordering::SeqCst),
        admitted,
        second_started: started_groups(&home, 2),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drain_that_raised_attaches_nothing_while_the_native_group_runs() {
    let run = run_incomplete_barrier(json!({ DRAIN: { "op_failed": "probe drain raised" } })).await;
    assert_incomplete_barrier_attached_nothing!(run, "a raised drain");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lookup_failure_attaches_nothing_while_the_native_group_runs() {
    let run = run_incomplete_barrier(json!({ CLASSIFY: { "reply": {
        "settled": false,
        "session_recovery_safe": false,
        "excluded_session_ids": [],
        "queued_run_ids": [],
        "queued_session_ids": [],
    } } }))
    .await;
    assert_incomplete_barrier_attached_nothing!(run, "a lookup failure");
}

/// What one spawn whose prerequisite slot `failing` failed showed.
struct WithheldRun {
    failing: RecoverySlot,
    /// Whether the spawn called its readiness op, and the failed steps it sent it.
    ready: bool,
    failed_steps: Option<Value>,
    /// Every op group of the table, and the ones `failing` gates.
    all: Vec<String>,
    withheld_groups: BTreeSet<String>,
    /// The lease's group statuses after admission.
    statuses: Option<Statuses>,
    /// Whether every other op group was started, and the groups that were.
    admitted: bool,
    started: BTreeSet<String>,
}

/// Every check of a [`WithheldRun`]: exactly the groups the failed slot gates, every one of
/// them, are withheld and never started, and every other op group runs.
macro_rules! assert_withheld_exactly_its_groups {
    ($run:expr) => {{
        let run: &WithheldRun = &$run;
        let failing = run.failing;
        assert!(run.ready, "{failing:?}: spawn 1's order ran");
        assert_eq!(
            run.failed_steps,
            Some(json!([failing.name(), "periodic_monitor_not_admittable"])),
            "{failing:?}: readiness reports that slot and the missing monitor group"
        );
        assert_eq!(
            run.withheld_groups.len(),
            2,
            "{failing:?}: the slot gates two groups"
        );
        assert!(
            run.started.is_disjoint(&run.withheld_groups),
            "{failing:?}: no withheld group was started: {:?}",
            run.started
        );
        assert!(
            run.statuses.is_some(),
            "{failing:?}: the lease built its registry and the generation was admitted"
        );
        let statuses = run.statuses.clone().unwrap_or_default();
        for group in &run.all {
            let status = statuses.group(group).expect("the table has the group");
            let expected = run
                .withheld_groups
                .contains(group)
                .then(|| format!("withheld:{failing:?}"));
            assert_eq!(
                status.withheld, expected,
                "{failing:?}: {group}'s withheld status"
            );
        }
        assert!(
            run.admitted,
            "{failing:?}: every other op group ran: {:?}",
            run.started
        );
    }};
}

/// Runs one spawn whose prerequisite slot `failing` fails and the other three succeed.
async fn run_with_failed_slot(failing: RecoverySlot) -> WithheldRun {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = LeaseProbe::new(gated_groups());
    let all = op_groups(&probe.groups);
    let script = json!({ "periodic_groups": all });
    let mut supervisor = fixture_supervisor(
        tempdir.path(),
        &script,
        RunnerMode::Rust,
        &probe,
        prerequisite_probes(failing),
    );
    let home = tempdir.path().to_path_buf();
    let withheld_groups = gated(failing);
    let expected: BTreeSet<String> = all
        .iter()
        .filter(|group| !withheld_groups.contains(*group))
        .cloned()
        .collect();
    // The statuses are read while the generation is attached: the stop that ends the run
    // detaches it, and a detached generation withholds nothing.
    let (ready, admitted, statuses) = supervise(&mut supervisor, async {
        let ready = ready_ran(&home, 1).await;
        let admitted = wait_until(ADMIT_WAIT, || started_groups(&home, 1) == expected).await;
        (ready, admitted, probe.statuses())
    })
    .await;
    WithheldRun {
        failing,
        ready,
        failed_steps: op_call(&home, 1, READY).map(|call| call["params"]["failed_steps"].clone()),
        all,
        withheld_groups,
        statuses,
        admitted,
        started: started_groups(&home, 1),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_cron_scheduler_slot_withholds_exactly_its_groups() {
    assert_withheld_exactly_its_groups!(run_with_failed_slot(RecoverySlot::CronScheduler).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_agent_lifecycle_monitor_slot_withholds_exactly_its_groups() {
    assert_withheld_exactly_its_groups!(
        run_with_failed_slot(RecoverySlot::AgentLifecycleMonitor).await
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_system_automation_start_slot_withholds_exactly_its_groups() {
    assert_withheld_exactly_its_groups!(
        run_with_failed_slot(RecoverySlot::SystemAutomationStart).await
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_core_services_slot_withholds_exactly_its_groups() {
    assert_withheld_exactly_its_groups!(run_with_failed_slot(RecoverySlot::CoreServices).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retire_arm_marks_recovery_pending_before_backoff_and_respawns() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = LeaseProbe::new(free_groups());
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let mut supervisor = fixture_supervisor(
        tempdir.path(),
        &script,
        RunnerMode::Rust,
        &probe,
        Vec::new(),
    );
    let (published, status_collector) = Published::collect(&supervisor);
    let (clients, client_collector) = Clients::collect(&supervisor);
    let home = tempdir.path().to_path_buf();
    let expected: BTreeSet<String> = op_groups(&probe.groups).into_iter().collect();
    let probe_clients = clients.clone();
    let current = supervisor.exchange_watch();
    let outcome = supervise(&mut supervisor, async move {
        let first = ready_ran(&home, 1).await;
        let attached = wait_until(ADMIT_WAIT, || probe_clients.published().contains(&1)).await;
        let first_client = current.borrow().clone();
        let answer = match first_client.map(|client| client.try_request(ambiguous_lend())) {
            Some(Ok(reply)) => reply.await.err(),
            Some(Err(error)) => Some(error),
            None => None,
        };
        // Without a retire there is no replacement to wait for.
        let second = answer.is_some() && ready_ran(&home, 2).await;
        let admitted = second
            && wait_until(ADMIT_WAIT, || {
                probe_clients.published().contains(&2) && started_groups(&home, 2) == expected
            })
            .await;
        (first, attached, answer, second, admitted, home)
    })
    .await;
    status_collector.abort();
    client_collector.abort();
    let (first, attached, answer, second, admitted, home) = outcome;
    assert!(first, "spawn 1's order ran");
    assert!(
        attached,
        "generation 1's client was published: {:?}",
        clients.list()
    );
    assert_eq!(
        answer,
        Some(ExchangeError::Unknown),
        "the ambiguous lend is Unknown, which retires the generation"
    );
    assert!(second, "the Retire arm respawned the worker");
    let backoffs = published.backoffs_between_starts();
    assert!(
        !backoffs.is_empty(),
        "a crash backoff came between the two spawns: {:?}",
        published.list()
    );
    assert!(
        backoffs.iter().all(|pending| *pending),
        "the row was pending before the backoff was published: {backoffs:?}"
    );
    let transitions = clients.transitions();
    let first_some = transitions.iter().position(|seen| *seen == Some(1));
    let second_some = transitions.iter().position(|seen| *seen == Some(2));
    assert!(
        matches!((first_some, second_some), (Some(one), Some(two))
            if one < two && transitions[one + 1..two].contains(&None)),
        "the watch read generation 1, then None, then generation 2: {transitions:?}"
    );
    assert!(
        admitted,
        "the replacement generation admitted every built op group: {:?}",
        started_groups(&home, 2)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retire_revokes_published_readiness_before_backoff() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let home = tempdir.path();
    let mut groups = free_groups();
    groups.push(
        crate::periodic::steps::groups()
            .into_iter()
            .find(|group| group.slots.contains(&RecoverySlot::AgentLifecycleMonitor))
            .expect("the registry declares a monitor group"),
    );
    let probe = LeaseProbe::new(groups);
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let mut supervisor = fixture_supervisor(home, &script, RunnerMode::Rust, &probe, Vec::new());
    let (published, collector) = Published::collect(&supervisor);
    let current = supervisor.exchange_watch();

    supervise(&mut supervisor, async {
        assert!(ready_ran(home, 1).await);
        let ready = || current.borrow().is_some() && !recovery_pending();
        assert!(
            wait_until(ADMIT_WAIT, ready).await,
            "the published row must be ready before generation 1 retires"
        );
        let client = current.borrow().clone().expect("generation 1 is attached");
        assert_eq!(client.generation(), 1);
        let request = client
            .try_request(ambiguous_lend())
            .expect("queue the lend");
        assert_eq!(request.await.err(), Some(ExchangeError::Unknown));
        assert!(ready_ran(home, 2).await, "Retire replaces generation 1");
        let backoffs = published.backoffs_between_starts();
        assert!(
            !backoffs.is_empty() && backoffs.iter().all(|pending| *pending),
            "backoff must be published with the row already pending: {backoffs:?}"
        );
    })
    .await;
    collector.abort();
}

/// What the supervisor showed a quiet window after a Retire naming a replaced generation.
struct StaleRetire {
    /// The worker starts it had reported, and whether any later spawn booted.
    starts: usize,
    booted: bool,
    /// The current worker's pid from its own boot record, and the latest pid the supervisor
    /// reported starting.
    serving_pid: Option<u32>,
    current_pid: Option<u32>,
    /// Whether the current worker's process still runs.
    serving_alive: bool,
    /// The generation of the client the watch reads.
    current_client: Option<u64>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retire_arm_ignores_a_stale_generation_and_the_current_worker_keeps_serving() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = LeaseProbe::new(free_groups());
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let mut supervisor = fixture_supervisor(
        tempdir.path(),
        &script,
        RunnerMode::Rust,
        &probe,
        Vec::new(),
    );
    let (published, status_collector) = Published::collect(&supervisor);
    let (clients, client_collector) = Clients::collect(&supervisor);
    let retire = supervisor.retire_sender();
    let current = supervisor.exchange_watch();
    let home = tempdir.path().to_path_buf();
    let probe_clients = clients.clone();
    let (attached, replaced, stale, control) = supervise(&mut supervisor, async move {
        let attached = ready_ran(&home, 1).await
            && wait_until(ADMIT_WAIT, || probe_clients.published().contains(&1)).await;
        // Generation 1 is replaced through its own exchange, so it becomes the stale one.
        let first_client = current.borrow().clone();
        if let Some(client) = first_client
            && let Ok(reply) = client.try_request(ambiguous_lend())
        {
            let _ = reply.await;
        }
        // Without generation 1's client there is no replacement to wait for.
        let replaced = attached
            && ready_ran(&home, 2).await
            && wait_until(ADMIT_WAIT, || probe_clients.published().contains(&2)).await;
        let serving_pid = boot_pid(&home, 2);
        let _ = retire.send(Retire { generation: 1 });
        let booted = wait_until(QUIET, || booted_after(&home, 2)).await;
        let stale = StaleRetire {
            starts: published.starts(),
            booted,
            serving_pid,
            current_pid: published.current_pid(),
            serving_alive: serving_pid.is_some_and(alive),
            current_client: current.borrow().as_ref().map(|client| client.generation()),
        };
        // The control: a Retire that names the current generation replaces it.
        let _ = retire.send(Retire { generation: 2 });
        let control = replaced && ready_ran(&home, 3).await;
        (attached, replaced, stale, control)
    })
    .await;
    status_collector.abort();
    client_collector.abort();
    assert!(
        attached,
        "generation 1's client was published: {:?}",
        clients.list()
    );
    assert!(replaced, "generation 2 replaced generation 1");
    assert_eq!(stale.starts, 2, "the stale Retire spawned nothing");
    assert!(
        !stale.booted,
        "no third worker booted after the stale Retire"
    );
    assert!(
        stale.serving_pid.is_some(),
        "generation 2's worker recorded its pid"
    );
    assert_eq!(
        stale.current_pid, stale.serving_pid,
        "the current worker's pid is unchanged after the stale Retire"
    );
    assert!(
        stale.serving_alive,
        "generation 2's worker process still runs after the stale Retire"
    );
    assert_eq!(
        stale.current_client,
        Some(2),
        "generation 2's client stays current after the stale Retire"
    );
    assert!(
        control,
        "a Retire naming the current generation replaces it"
    );
}

/// What the supervisor showed a quiet window after a second Retire for a generation that the
/// first Retire already replaced.
struct DuplicateRetire {
    /// The statuses and watch readings published before and after the second Retire.
    statuses_before: Vec<(BackendStatus, bool)>,
    statuses_after: Vec<(BackendStatus, bool)>,
    clients_before: Vec<Option<u64>>,
    clients_after: Vec<Option<u64>>,
    /// Whether any spawn after the replacement booted.
    booted: bool,
    /// The replacement's pid from its boot record, and whether its process still runs.
    serving_pid: Option<u32>,
    serving_alive: bool,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_retire_for_a_replaced_generation_through_the_public_sender_is_ignored() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = LeaseProbe::new(free_groups());
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let mut supervisor = fixture_supervisor(
        tempdir.path(),
        &script,
        RunnerMode::Rust,
        &probe,
        Vec::new(),
    );
    let (published, status_collector) = Published::collect(&supervisor);
    let (clients, client_collector) = Clients::collect(&supervisor);
    let retire = supervisor.retire_sender();
    let home = tempdir.path().to_path_buf();
    let probe_clients = clients.clone();
    let (attached, replaced, duplicate) = supervise(&mut supervisor, async move {
        let attached = ready_ran(&home, 1).await
            && wait_until(ADMIT_WAIT, || probe_clients.published().contains(&1)).await;
        // The first Retire, from a holder other than the exchange, replaces generation 1.
        let _ = retire.send(Retire { generation: 1 });
        let replaced = attached
            && ready_ran(&home, 2).await
            && wait_until(ADMIT_WAIT, || probe_clients.published().contains(&2)).await;
        let statuses_before = published.list();
        let clients_before = probe_clients.list();
        let serving_pid = boot_pid(&home, 2);
        // The second Retire for the same generation arrives after the respawn.
        let _ = retire.send(Retire { generation: 1 });
        let booted = wait_until(QUIET, || booted_after(&home, 2)).await;
        let duplicate = DuplicateRetire {
            statuses_before,
            statuses_after: published.list(),
            clients_before,
            clients_after: probe_clients.list(),
            booted,
            serving_pid,
            serving_alive: serving_pid.is_some_and(alive),
        };
        (attached, replaced, duplicate)
    })
    .await;
    status_collector.abort();
    client_collector.abort();
    assert!(
        attached,
        "generation 1's client was published: {:?}",
        clients.list()
    );
    assert!(
        replaced,
        "the first Retire through the public sender replaced generation 1: {:?}",
        clients.list()
    );
    assert!(
        !duplicate.booted,
        "the second Retire spawned no third worker"
    );
    assert_eq!(
        duplicate.statuses_after, duplicate.statuses_before,
        "the second Retire published no status"
    );
    assert_eq!(
        duplicate.clients_after, duplicate.clients_before,
        "the second Retire left the current client alone"
    );
    assert_eq!(
        duplicate.clients_after.last(),
        Some(&Some(2)),
        "the replacement's client stays current"
    );
    assert!(
        duplicate.serving_pid.is_some() && duplicate.serving_alive,
        "the replacement's worker still runs: {:?}",
        duplicate.serving_pid
    );
}

// The recovery order's no-work slots.

/// A startup row that keeps nothing.
struct QuietRow;

impl RecoveryRow for QuietRow {
    fn pending(&self) {}
    fn ready(&self) {}
    fn record(&self, _name: &'static str, _outcome: StepOutcome) {}
}

/// The default reply of each worker op of the order.
fn default_reply(op: &str) -> Value {
    match op {
        DRAIN => json!({
            "_type": "HookInboxBarrierResult",
            "replayed": 0,
            "timed_out": false,
            "unresolved_run_ids": [],
            "unresolved_session_ids": [],
            "residue_hook_count": 0,
            "live_hook_count": 0,
            "receipt_count": 0,
        }),
        CLASSIFY => json!({
            "settled": true,
            "session_recovery_safe": true,
            "excluded_session_ids": [],
            "queued_run_ids": [],
            "queued_session_ids": [],
        }),
        READY => json!(true),
        // The two ops whose replies carry step records for the startup row: none here.
        MONITOR | PIPELINE => json!({ "completed": [], "errors": [] }),
        CRON_RECONCILE_OP => json!({
            "_type": "CronReconcileOutput",
            "linked": 0,
            "held": [],
            "interrupted": 0,
            "requeued": 0,
        }),
        _ => Value::Null,
    }
}

/// One clean reply for each worker op the compiled order runs in `mode`, in order, numbered
/// as the session numbers its invokes. The cron slot sends the cron startup reconcile op.
fn clean_order_channel(generation: u64, mode: RunMode) -> ScriptedChannel {
    let node = mode == RunMode::Node;
    let ops: Vec<&str> = RECOVERY_ORDER
        .iter()
        .filter(|entry| !entry.slot.pre_spawn())
        .filter(|entry| !((entry.hub_only && node) || (entry.node_only && !node)))
        .filter_map(|entry| match entry.slot {
            RecoverySlot::CronScheduler => Some(CRON_RECONCILE_OP),
            _ => entry.python_op,
        })
        .collect();
    ScriptedChannel::replying(ops.into_iter().enumerate().map(|(index, op)| {
        Ok(json!({
            "protocol_version": WORKER_PROTOCOL_VERSION,
            "generation": generation,
            "operation_id": format!("{generation}:{}", index + 1),
            "result": default_reply(op),
        })
        .to_string()
        .into_bytes())
    }))
}

/// Runs one clean order of the compiled table in `mode` and returns its succeeded and failed
/// slots, with whether the order completed.
async fn clean_order(mode: RunMode) -> (Vec<RecoverySlot>, Vec<RecoverySlot>, bool) {
    const GENERATION: u64 = 3;
    let progress = RecoveryProgress::new();
    let driver = RecoveryDriver::new(
        RECOVERY_ORDER,
        Vec::new(),
        Vec::new(),
        FamilyContext::unconfigured(),
        progress.clone(),
        mode,
        BIND_MS,
    );
    // This order runs with no periodic registry, which a Rust-mode readiness slot refuses.
    driver.monitor_readiness.set_runner_mode(RunnerMode::Python);
    let mut channel = clean_order_channel(GENERATION, mode);
    let mut session = WorkerSession::new(GENERATION).expect("a nonzero generation");
    let round = Round {
        n: 1,
        kind: SpawnKind::FirstStart,
        horizon: HorizonRule::Bind(BIND_MS),
    };
    let report = driver
        .run_order(&mut channel, &mut session, round, BIND_MS, &QuietRow)
        .await
        .expect("a clean order ends Ok");
    let reached = progress.current();
    assert_eq!(report.failed, reached.failed);
    (reached.succeeded, reached.failed, reached.complete)
}

#[tokio::test]
async fn the_core_services_and_system_automation_slots_succeed_on_a_hub() {
    let (succeeded, failed, complete) = clean_order(RunMode::Hub).await;
    assert!(complete, "the order completed");
    assert!(failed.is_empty(), "nothing failed: {failed:?}");
    assert!(
        succeeded.contains(&RecoverySlot::RecoveryReady),
        "the readiness op ran: {succeeded:?}"
    );
    for slot in [
        RecoverySlot::CoreServices,
        RecoverySlot::SystemAutomationStart,
    ] {
        assert!(
            succeeded.contains(&slot),
            "the no-work slot {slot:?} succeeds on a hub: {succeeded:?}"
        );
    }
    assert!(
        !succeeded.contains(&RecoverySlot::NodeMachineLocalLifecycle),
        "the node-only slot is skipped on a hub"
    );
}

#[tokio::test]
async fn the_node_machine_local_lifecycle_slot_succeeds_on_a_node() {
    let (succeeded, failed, complete) = clean_order(RunMode::Node).await;
    assert!(complete, "the order completed");
    assert!(failed.is_empty(), "nothing failed: {failed:?}");
    assert!(
        succeeded.contains(&RecoverySlot::RecoveryReady),
        "the readiness op ran: {succeeded:?}"
    );
    assert!(
        succeeded.contains(&RecoverySlot::NodeMachineLocalLifecycle),
        "the no-work slot succeeds on a node: {succeeded:?}"
    );
    for slot in [
        RecoverySlot::CoreServices,
        RecoverySlot::SystemAutomationStart,
    ] {
        assert!(
            !succeeded.contains(&slot),
            "the hub-only slot {slot:?} is skipped on a node"
        );
    }
}

/// A script whose one op group never finishes: each poll answers `running`, so the group polls
/// the worker at the poll backoff for as long as gdaemon keeps sending it frames.
fn endless_poll_script(record_sigterm: bool) -> Value {
    json!({
        "periodic_groups": [FREE_A],
        "periodic.poll": {"reply": {"status": "running"}},
        "record_sigterm": record_sigterm,
    })
}

/// The op group of [`endless_poll_script`], with no other op group.
fn endless_poll_groups() -> Vec<GroupSpec> {
    vec![native_group(), python_group(FREE_A, Vec::new())]
}

/// The wall-clock millisecond of spawn 1's first recorded SIGTERM.
fn sigterm_ms(home: &Path) -> Option<u64> {
    records(home)
        .into_iter()
        .find(|record| record["spawn"] == json!(1) && record["kind"] == json!("signal"))
        .and_then(|record| record["ms"].as_u64())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_drain_sends_the_signalled_worker_no_periodic_frame() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = LeaseProbe::new(endless_poll_groups());
    let mut supervisor = fixture_supervisor(
        tempdir.path(),
        &endless_poll_script(true),
        RunnerMode::Rust,
        &probe,
        Vec::new(),
    );
    let home = tempdir.path().to_path_buf();
    let polling = supervise(&mut supervisor, async {
        ready_ran(&home, 1).await
            && wait_until(ADMIT_WAIT, || {
                periodic_calls(&home, 1)
                    .iter()
                    .filter(|call| call["name"] == json!("periodic.poll"))
                    .count()
                    >= 2
            })
            .await
    })
    .await;
    assert!(polling, "the op group was polling before the stop");
    let signalled = sigterm_ms(&home).expect("the stop drain signalled the worker");
    let late: Vec<Value> = periodic_calls(&home, 1)
        .into_iter()
        .filter(|call| call["ms"].as_u64().is_some_and(|ms| ms > signalled))
        .collect();
    // The worker stamps a frame when it reads it and the signal when its handler runs, so a
    // frame gdaemon wrote before the stop can still read as later than the signal. The one
    // group has at most one exchange in flight, so a correct drain shows at most that one
    // frame. An exchange left open keeps polling through the 5 s grace and shows several.
    assert!(
        late.len() <= 1,
        "gdaemon sent the signalled worker periodic frames during its drain: {late:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_announced_stop_sends_the_worker_no_further_periodic_frame() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = LeaseProbe::new(endless_poll_groups());
    let mut supervisor = fixture_supervisor(
        tempdir.path(),
        &endless_poll_script(false),
        RunnerMode::Rust,
        &probe,
        Vec::new(),
    );
    let home = tempdir.path().to_path_buf();
    let (polling, before, grew) = supervise(&mut supervisor, async {
        let polling = ready_ran(&home, 1).await
            && wait_until(ADMIT_WAIT, || periodic_calls(&home, 1).len() >= 3).await;
        // The worker announces its own stop, as Python's admin shutdown route does before it
        // requests the runner's shutdown.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock is past the epoch")
            .as_secs_f64();
        std::fs::write(
            home.join("shutdown_intent_active.json"),
            json!({"timestamp": now, "intent": "stop", "source": "http_shutdown"}).to_string(),
        )
        .expect("write the intent marker");
        // The supervisor reads the marker on its next one-second heartbeat, which nothing
        // outside it signals, so the test waits out two beats and then watches a quiet window
        // in which the endless poll would otherwise write at least one frame.
        // test-quality: allow SLEEP_IN_TEST -- real-time heartbeat with no observable read
        tokio::time::sleep(Duration::from_secs(2)).await;
        let before = periodic_calls(&home, 1).len();
        let grew = wait_until(QUIET, || periodic_calls(&home, 1).len() > before).await;
        (polling, before, grew)
    })
    .await;
    assert!(polling, "the op group was polling before the announcement");
    assert!(
        !grew,
        "gdaemon kept sending the announced worker periodic frames past call {before}: {:?}",
        periodic_calls(&home, 1)
    );
}

// The lifecycle op handle.

/// A recovery op the fixture serves with no params; its default reply is 0.
const SANDBOX: &str = "recovery.sandbox_reaping";
/// How long one call through the op handle may take.
const OP_DEADLINE: Duration = Duration::from_secs(30);

/// How many times spawn `spawn` was called with `op`.
fn op_calls(home: &Path, spawn: u64, op: &str) -> usize {
    spawn_ops(home, spawn)
        .iter()
        .filter(|record| record["name"] == json!(op))
        .count()
}

/// What the op handle answered across one supervised lifetime.
struct OpsRun {
    /// Whether generation 1 attached, and the handle's generation then.
    attached: bool,
    first_generation: Option<u64>,
    /// The first call's answer, and whether it reached spawn 1.
    first: Result<Value, OpError>,
    first_reached: bool,
    /// The answer once generation 1's stop flag was set, and whether a frame followed it.
    stopped: Result<Value, OpError>,
    stopped_wrote: bool,
    /// Whether generation 2 replaced it on the handle, and the call that followed.
    replaced: bool,
    fresh: Result<Value, OpError>,
    fresh_reached: bool,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_worker_ops_handle_follows_each_generation_with_a_fresh_stop_flag() {
    let tempdir = tempfile::tempdir().expect("a temporary home");
    let probe = LeaseProbe::new(free_groups());
    let script = json!({ "periodic_groups": [FREE_A, FREE_B] });
    let mut supervisor = fixture_supervisor(
        tempdir.path(),
        &script,
        RunnerMode::Rust,
        &probe,
        Vec::new(),
    );
    let ops = supervisor.worker_ops();
    let unattached = ops
        .invoke(SANDBOX, json!({}), Instant::now() + OP_DEADLINE)
        .await;
    let (clients, client_collector) = Clients::collect(&supervisor);
    let retire = supervisor.retire_sender();
    let home = tempdir.path().to_path_buf();
    let handle = ops.clone();
    let run = supervise(&mut supervisor, async move {
        let attached = ready_ran(&home, 1).await
            && wait_until(ADMIT_WAIT, || clients.published().contains(&1)).await;
        let first_generation = handle.current().map(|client| client.generation());
        let before = op_calls(&home, 1, SANDBOX);
        let first = handle
            .invoke(SANDBOX, json!({}), Instant::now() + OP_DEADLINE)
            .await;
        let first_reached = op_calls(&home, 1, SANDBOX) == before + 1;
        if let Some(client) = handle.current() {
            client.stop_flag().set();
        }
        let stopped = handle
            .invoke(SANDBOX, json!({}), Instant::now() + OP_DEADLINE)
            .await;
        let stopped_wrote = op_calls(&home, 1, SANDBOX) > before + 1;
        let _ = retire.send(Retire { generation: 1 });
        let replaced = ready_ran(&home, 2).await
            && wait_until(ADMIT_WAIT, || {
                handle
                    .current()
                    .is_some_and(|client| client.generation() == 2)
            })
            .await;
        let before = op_calls(&home, 2, SANDBOX);
        let fresh = handle
            .invoke(SANDBOX, json!({}), Instant::now() + OP_DEADLINE)
            .await;
        let fresh_reached = op_calls(&home, 2, SANDBOX) == before + 1;
        OpsRun {
            attached,
            first_generation,
            first,
            first_reached,
            stopped,
            stopped_wrote,
            replaced,
            fresh,
            fresh_reached,
        }
    })
    .await;
    client_collector.abort();
    let ended = ops
        .invoke(SANDBOX, json!({}), Instant::now() + OP_DEADLINE)
        .await;
    assert_eq!(
        unattached,
        Err(OpError::NotServing),
        "before any Ready the handle serves nothing"
    );
    assert!(run.attached, "generation 1 attached");
    assert_eq!(
        run.first_generation,
        Some(1),
        "the Ready arm published generation 1's op client"
    );
    assert_eq!(
        run.first,
        Ok(json!(0)),
        "the call returned the worker's reply"
    );
    assert!(run.first_reached, "the call reached generation 1's worker");
    assert_eq!(
        run.stopped,
        Err(OpError::Channel),
        "generation 1's stop flag refuses its calls"
    );
    assert!(!run.stopped_wrote, "no frame followed the stop");
    assert!(
        run.replaced,
        "generation 2 replaced generation 1 on the handle"
    );
    assert_eq!(
        run.fresh,
        Ok(json!(0)),
        "generation 2's own flag is unset after generation 1 stopped"
    );
    assert!(run.fresh_reached, "the call reached generation 2's worker");
    assert_eq!(
        ended,
        Err(OpError::NotServing),
        "after the lease work ends the handle serves nothing"
    );
}

// The stop driver's tests run the same fixture worker with its SIGTERM handler added.
#[path = "stop_tests/mod.rs"]
mod stop_tests;

#[path = "periodic_tests/construct.rs"]
mod construct;

#[path = "periodic_tests/prune_startup_marks.rs"]
mod prune_startup_marks;

#[path = "periodic_tests/run_lease.rs"]
mod run_lease;

// The daemon's own lease, read from the bootstrap file under its home.

/// A worker port whose `periodic.schedule` builds every op group of `groups` with one Python
/// segment and a first run of 0, and which records the group of each `periodic.start` and
/// answers it closed.
struct BuildsEveryGroup {
    groups: Vec<String>,
    started: Arc<Mutex<BTreeSet<String>>>,
}

impl crate::periodic::WorkerPort for BuildsEveryGroup {
    fn request(&self, request: crate::periodic::PeriodicRequest) -> crate::periodic::PortFuture {
        use crate::periodic::{Delivered, PeriodicRequest, PortError};
        let answer = match request {
            PeriodicRequest::Schedule { .. } => {
                let groups: Vec<Value> = self
                    .groups
                    .iter()
                    .map(|group| {
                        json!({
                            "group": group,
                            "first_run_ms": 0,
                            "segments": [{"segment": 0, "kind": "python"}],
                        })
                    })
                    .collect();
                Ok(Delivered {
                    reply: json!({ "groups": groups }),
                    dispatched_at: Instant::now(),
                    received_at: Instant::now(),
                })
            }
            PeriodicRequest::Start { group, .. } => {
                lock(&self.started).insert(group);
                Err(PortError::Closed)
            }
            _ => Err(PortError::Closed),
        };
        Box::pin(async move { answer })
    }
}

/// What the daemon's lease under `home` admits.
struct DaemonLease {
    hub: bool,
    bound_natives: usize,
    /// The op groups a generation with every slot succeeded admitted.
    admitted: BTreeSet<String>,
    /// The hub-only op groups of the table.
    hub_only: BTreeSet<String>,
}

/// Builds the daemon's lease from `home`, attaches one generation whose every slot succeeded,
/// and returns what it admitted once some op group started.
async fn daemon_lease_under(home: &Path) -> DaemonLease {
    let (registry, deps) = super::daemon_lease(
        home,
        NATIVE_STEPS,
        &BTreeSet::new(),
        None,
        None,
        false,
        None,
    );
    let bound_natives = registry.bound_natives().len();
    let op_specs: Vec<GroupSpec> = registry
        .groups()
        .into_iter()
        .filter(|spec| spec.origin == GroupOrigin::WorkerRow)
        .collect();
    let hub_only = op_specs
        .iter()
        .filter(|spec| spec.hub_only)
        .map(|spec| spec.group.clone())
        .collect();
    let succeeded: BTreeSet<RecoverySlot> = op_specs
        .iter()
        .flat_map(|spec| {
            spec.slots
                .iter()
                .chain(spec.node_slots.iter().flatten())
                .copied()
        })
        .collect();
    let started = Arc::new(Mutex::new(BTreeSet::new()));
    let handle = crate::periodic::start(RunnerMode::Rust, Arc::clone(&registry), deps)
        .expect("a Rust-mode driver starts");
    handle.attach(crate::periodic::Attachment {
        generation: 1,
        port: Arc::new(BuildsEveryGroup {
            groups: op_specs.iter().map(|spec| spec.group.clone()).collect(),
            started: Arc::clone(&started),
        }),
        succeeded,
        owner_proof: None,
        held: BTreeMap::new(),
    });
    let admitted = wait_until(ADMIT_WAIT, || !lock(&started).is_empty()).await;
    // Every admitted group is marked enabled in one pass, so the enabled set is the admission.
    let enabled: BTreeSet<String> = registry
        .statuses()
        .groups
        .into_iter()
        .filter(|status| status.enabled)
        .map(|status| status.group)
        .collect();
    handle.drain().await;
    assert!(admitted, "an op group started");
    DaemonLease {
        hub: deps.hub,
        bound_natives,
        admitted: enabled,
        hub_only,
    }
}

#[tokio::test]
async fn an_unreadable_bootstrap_binds_no_native_and_admits_no_hub_only_group() {
    let home = tempfile::tempdir().expect("a temporary home");
    // A directory where the bootstrap file belongs: it exists, and it does not read.
    std::fs::create_dir(home.path().join("bootstrap.yaml")).expect("the unreadable bootstrap");
    let lease = daemon_lease_under(home.path()).await;
    assert!(!lease.hub, "an unreadable bootstrap is not a hub");
    assert_eq!(lease.bound_natives, 0, "no native step is bound");
    assert!(
        lease.admitted.is_disjoint(&lease.hub_only),
        "no hub-only group is admitted: {:?}",
        lease.admitted
    );
    assert!(
        !lease.admitted.is_empty(),
        "the groups a node runs are admitted"
    );
}

#[tokio::test]
async fn a_missing_bootstrap_is_a_hub_that_admits_the_hub_only_groups() {
    let home = tempfile::tempdir().expect("a temporary home");
    let lease = daemon_lease_under(home.path()).await;
    assert!(lease.hub, "the default mode is a hub");
    assert_eq!(
        lease.bound_natives, 0,
        "no database URL binds no native step"
    );
    assert!(!lease.hub_only.is_empty(), "the table has hub-only groups");
    assert!(
        lease.hub_only.is_subset(&lease.admitted),
        "every hub-only group is admitted: {:?}",
        lease.admitted
    );
}

/// A family that only names itself, for the activation entries the native-family set reads.
struct NamedFamily(&'static str);

impl gobby_core::route_family::RouteFamily<()> for NamedFamily {
    fn name(&self) -> &'static str {
        self.0
    }
    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }
    fn router(&self) -> axum::Router<()> {
        axum::Router::new()
    }
}

static GATED_FAMILY: NamedFamily = NamedFamily("probe-gated-family");
const UNGATED_STEP: &str = "probe-ungated-step";

/// A context for constructors that read nothing from it.
fn unused() -> NativeContext<'static> {
    NativeContext {
        database_url: "postgresql://unused",
        home: Path::new("/unused"),
        fence: None,
        family: None,
        native_families: None,
        clock: None,
    }
}

fn probe_native(_context: &NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(ProbeNative {
        runs: Arc::default(),
        stubborn: false,
        ended: Arc::default(),
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_bind_failure_withholds_unreached_owner() {
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::family::lifecycle::ActivationEntry;

    use crate::lifecycle::ownership::{OwnerKey, OwnerRow};
    use crate::lifecycle::service_inventory::StartEntry;

    const GROUP: &str = "mcp-oauth-keepalive";
    const STEP: &str = "oauth-keepalive";
    let ctx = FamilyContext::unconfigured();
    let activation = [ActivationEntry {
        family: &GATED_FAMILY,
        backend: RouteBackend::Native,
    }];
    let cut = OwnerRow {
        keys: &[
            OwnerKey::Start(StartEntry::ExpansionCleanup),
            OwnerKey::PeriodicStep(STEP),
        ],
        family: GATED_FAMILY.0,
        cut: |_| true,
    };
    let mut observed = Vec::new();
    for failed in [false, true] {
        let mut mapped = python_group(GROUP, Vec::new());
        mapped.segments = vec![SegmentSpec::Python {
            steps: vec![STEP.to_owned()],
        }];
        let registry = Arc::new(Registry::new(vec![
            mapped,
            python_group(FREE_A, Vec::new()),
        ]));
        let runs = Arc::new(AtomicUsize::new(0));
        registry
            .bind_native(
                STEP,
                Arc::new(ProbeNative {
                    runs: Arc::clone(&runs),
                    stubborn: false,
                    ended: Arc::default(),
                }),
            )
            .expect("bind the mapped native probe");
        let mut script = json!({SCHEDULE: {"reply": {"groups": [
            {"group": GROUP, "first_run_ms": 0,
                "segments": [{"segment": 0, "kind": "native", "step": STEP}]},
            {"group": FREE_A, "first_run_ms": 0,
                "segments": [{"segment": 0, "kind": "python"}]}
        ]}}});
        if failed {
            script["services.start.embedding_check"] = json!({"op_failed": "fixture failure"});
        }
        let home = tempfile::tempdir().expect("temporary worker home");
        let build = Arc::clone(&registry);
        let mut supervisor = BackendSupervisor::with_runner(
            None,
            claim(home.path()),
            fixture_config(home.path(), &script),
            RunnerMode::Rust,
        )
        .with_recovery(recovery_driver(Vec::new()))
        .with_periodic(move || Arc::clone(&build), HUB)
        .with_owner_table(std::slice::from_ref(&cut), &activation, &ctx)
        .expect("valid startup and periodic ownership claim");
        let settled = supervise(&mut supervisor, async {
            if !ready_ran(home.path(), 1).await {
                return false;
            }
            wait_until(ADMIT_WAIT, || {
                started_groups(home.path(), 1).contains(FREE_A)
                    && registry
                        .statuses()
                        .group(GROUP)
                        .is_some_and(|row| row.last_result.is_some() || row.withheld.is_some())
            })
            .await
        })
        .await;

        assert!(
            settled,
            "the worker control completes admission, failed={failed}"
        );
        let ops = records(home.path());
        assert!(
            ops.iter()
                .any(|row| row["name"] == "services.start.http_serve")
        );
        assert!(
            ops.iter()
                .all(|row| row["name"] != "services.start.expansion_cleanup")
        );
        assert!(!started_groups(home.path(), 1).contains(GROUP));
        observed.push(runs.load(Ordering::SeqCst));
    }
    assert_eq!(
        observed,
        [1, 0],
        "a bound listener cannot prove an unreached omission"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_complete_waits_for_current_start_omission_across_respawn() -> anyhow::Result<()> {
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::family::lifecycle::ActivationEntry;

    use crate::front_door::FrontDoorState;
    use crate::lifecycle::ownership::{OwnerKey, OwnerRow};
    use crate::lifecycle::service_inventory::StartEntry;

    #[derive(Default)]
    struct CompletionProbe(AtomicUsize);
    impl gobby_core::route_family::RouteFamily<FrontDoorState> for CompletionProbe {
        fn name(&self) -> &'static str {
            "probe-recovery-completion"
        }

        fn prefixes(&self) -> &'static [&'static str] {
            &[]
        }

        fn router(&self) -> axum::Router<FrontDoorState> {
            axum::Router::new()
        }

        fn recovery_complete<'a>(
            &'a self,
            _ctx: &'a FamilyContext,
        ) -> BoxFut<'a, Result<(), HookError>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    const EMBEDDING: &str = "services.start.embedding_check";
    let home = tempfile::tempdir()?;
    let path = home.path();
    let script = json!({"by_spawn": {
        "1": {EMBEDDING: {"op_failed": "fixture failure"}},
        "2": {EMBEDDING: {"park": true}},
    }});
    let probe = Box::leak(Box::new(CompletionProbe::default()));
    let activation = [ActivationEntry {
        family: probe,
        backend: RouteBackend::Native,
    }];
    let ctx = FamilyContext::unconfigured();
    let cut = OwnerRow {
        keys: &[OwnerKey::Start(StartEntry::ExpansionCleanup)],
        family: "probe-recovery-completion",
        cut: |_| true,
    };
    let recovery = Arc::new(RecoveryDriver::new(
        RECOVERY_ORDER,
        Vec::new(),
        activation.to_vec(),
        FamilyContext::unconfigured(),
        RecoveryProgress::new(),
        RunMode::Standalone,
        BIND_MS,
    ));
    let mut supervisor = BackendSupervisor::with_runner(
        None,
        claim(path),
        fixture_config(path, &script),
        RunnerMode::Rust,
    )
    .with_recovery(Arc::clone(&recovery))
    .with_owner_table(&[cut], &activation, &ctx)?;
    let client = supervisor.exchange_watch();
    let observed = supervise(&mut supervisor, async {
        assert!(ready_ran(path, 1).await);
        assert!(wait_until(ADMIT_WAIT, || client.borrow().is_some()).await);
        let first = probe.0.load(Ordering::SeqCst);
        let current = client.borrow().clone().expect("first worker attached");
        let reply = current
            .try_request(ambiguous_lend())
            .expect("submit retirement request to the first worker");
        assert_eq!(reply.await.err(), Some(ExchangeError::Unknown));

        assert!(wait_until(ADMIT_WAIT, || path.join("op-parked").exists()).await);
        let parked = probe.0.load(Ordering::SeqCst);
        std::fs::write(path.join("op-release"), "")?;
        assert!(ready_ran(path, 2).await);
        assert!(
            wait_until(ADMIT_WAIT, || client
                .borrow()
                .as_ref()
                .is_some_and(|attached| attached.generation() == 2))
            .await
        );
        Ok::<_, anyhow::Error>([first, parked, probe.0.load(Ordering::SeqCst)])
    })
    .await?;

    let trace = records(path);
    let start_calls = |spawn: u64, op: &str| {
        trace
            .iter()
            .filter(|record| {
                record["kind"] == "start" && record["spawn"] == spawn && record["name"] == op
            })
            .count()
    };
    assert_eq!(start_calls(1, "services.start.http_serve"), 1);
    assert_eq!(start_calls(2, EMBEDDING), 1);
    assert_eq!(start_calls(1, "services.start.expansion_cleanup"), 0);
    assert_eq!(start_calls(2, "services.start.expansion_cleanup"), 0);
    assert_eq!(observed, [0, 0, 1]);
    Ok(())
}

/// The native group, gated on `GATED_FAMILY`, beside an ungated native group.
fn gated_lease() -> (Registry, [NativeEntry; 2]) {
    fn ungated_group() -> GroupSpec {
        let mut ungated = native_group();
        ungated.group = "probe-ungated".to_owned();
        ungated.segments = vec![SegmentSpec::Native {
            step: UNGATED_STEP.to_owned(),
            skip_rest_on_error: false,
            error_scope: "pass".to_owned(),
        }];
        ungated
    }
    let entries = [
        NativeEntry::generation(
            NATIVE_GROUP,
            NATIVE_STEP,
            Some(GATED_FAMILY.0),
            false,
            native_group,
            probe_native,
        )
        .cut(PROBE_CUT, |id, context| {
            id == PROBE_CUT && context.home == Path::new("/unused")
        }),
        NativeEntry::generation(
            "probe-ungated",
            UNGATED_STEP,
            None,
            false,
            ungated_group,
            probe_native,
        ),
    ];
    (
        Registry::new(vec![native_group(), ungated_group()]),
        entries,
    )
}

const STAGED_GROUP: &str = "probe-staged";
const STAGED_A: &str = "probe-staged-a";
const STAGED_B: &str = "probe-staged-b";
const STAGED_SINGLE: &str = "probe-staged-single";
const STAGED_KEYS: &[(&str, &str)] = &[(STAGED_GROUP, STAGED_A), (STAGED_GROUP, STAGED_B)];

fn refused_native(_context: &NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>> {
    Err(std::io::Error::other("fixture constructor refused"))
}

/// An atomic row contains only A and B; an explicit cohort leaves the independent
/// singleton in the same row, so it can bind even when the pair cannot.
fn staged_fixture(
    atomic_row: bool,
    second: Option<crate::periodic::natives::Construct>,
) -> (Registry, Vec<NativeEntry>) {
    let mut group = python_group(STAGED_GROUP, Vec::new());
    let mut steps = vec![STAGED_A.to_owned(), STAGED_B.to_owned()];
    let single_group = if atomic_row {
        STAGED_SINGLE
    } else {
        STAGED_GROUP
    };
    if !atomic_row {
        steps.push(STAGED_SINGLE.to_owned());
    }
    group.segments = vec![SegmentSpec::Python { steps }];
    let mut groups = vec![group];
    if atomic_row {
        let mut single = python_group(single_group, Vec::new());
        single.segments = vec![SegmentSpec::Python {
            steps: vec![STAGED_SINGLE.to_owned()],
        }];
        groups.push(single);
    }
    let stage = |entry: NativeEntry| {
        if atomic_row {
            entry.atomic_row()
        } else {
            entry.cohort(STAGED_KEYS)
        }
    };
    let mut entries = vec![stage(NativeEntry::existing(
        STAGED_GROUP,
        STAGED_A,
        None,
        false,
        probe_native,
    ))];
    if let Some(construct) = second {
        entries.push(stage(NativeEntry::existing(
            STAGED_GROUP,
            STAGED_B,
            None,
            false,
            construct,
        )));
    }
    entries.push(NativeEntry::existing(
        single_group,
        STAGED_SINGLE,
        None,
        false,
        probe_native,
    ));
    (Registry::new(groups), entries)
}

#[test]
fn missing_cohort_member_keeps_all_python() {
    for atomic_row in [false, true] {
        for second in [
            None,
            Some(refused_native as crate::periodic::natives::Construct),
        ] {
            let (registry, entries) = staged_fixture(atomic_row, second);
            super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);

            assert_eq!(
                registry.bound_natives(),
                [STAGED_SINGLE.to_owned()],
                "a missing or refused member must leave the entire pair in Python"
            );
            let groups = registry.groups();
            assert_eq!(
                groups[0].segments[0],
                SegmentSpec::Python {
                    steps: vec![STAGED_A.to_owned(), STAGED_B.to_owned()],
                }
            );
            assert_eq!(
                registry.statuses().refused_bindings,
                [format!("{STAGED_GROUP}:cohort_incomplete")],
                "record one fixed cohort refusal, with no constructor error detail"
            );
        }
    }
}

#[test]
fn partial_model_metadata_cohort_leaves_all_slots_with_the_worker() {
    let group = "model-metadata-refresh";
    let row = crate::periodic::steps::groups()
        .into_iter()
        .find(|row| row.group == group)
        .unwrap();
    let registry = Registry::new(vec![row.clone()]);
    let entries: Vec<_> = crate::periodic::natives::NATIVE_STEPS
        .iter()
        .copied()
        .filter(|entry| entry.group == group && entry.step != "fetch-models")
        .collect();
    assert_eq!(entries.len(), 2, "stage the two non-writing slots only");
    super::bind_natives(
        &registry,
        &entries,
        &unused(),
        &BTreeSet::from(["ai"]),
        true,
    );

    assert!(registry.bound_natives().is_empty());
    assert_eq!(registry.groups(), [row]);
    assert_eq!(
        registry.statuses().refused_bindings,
        [format!("{group}:cohort_incomplete")],
    );
}

#[test]
fn staged_group_binds_all_once() {
    for atomic_row in [false, true] {
        let (registry, entries) = staged_fixture(atomic_row, Some(probe_native));
        super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
        assert_eq!(
            registry.bound_natives(),
            [
                STAGED_A.to_owned(),
                STAGED_B.to_owned(),
                STAGED_SINGLE.to_owned()
            ]
        );
        let projected: Vec<String> = registry
            .groups()
            .into_iter()
            .flat_map(|group| group.segments)
            .map(|segment| match segment {
                SegmentSpec::Native { step, .. } => step,
                SegmentSpec::Python { steps } => panic!("unexpected Python stages: {steps:?}"),
            })
            .collect();
        assert_eq!(projected, [STAGED_A, STAGED_B, STAGED_SINGLE]);
        assert!(registry.statuses().refused_bindings.is_empty());
    }
}

/// Observe both the advertised bindings and the actual row projection, along with the
/// fixed status reason. Every red below compares this state at its own assertion.
fn staged_state(registry: &Registry) -> (Vec<String>, Vec<SegmentSpec>, Vec<String>) {
    (
        registry.bound_natives(),
        registry.groups().remove(0).segments,
        registry.statuses().refused_bindings,
    )
}

fn refused_staged_state(
    reason: &str,
    singleton_claimed: bool,
) -> (Vec<String>, Vec<SegmentSpec>, Vec<String>) {
    let mut python = vec![STAGED_A.to_owned(), STAGED_B.to_owned()];
    let (bound, segments) = if singleton_claimed {
        python.push(STAGED_SINGLE.to_owned());
        (Vec::new(), vec![SegmentSpec::Python { steps: python }])
    } else {
        (
            vec![STAGED_SINGLE.to_owned()],
            vec![
                SegmentSpec::Python { steps: python },
                SegmentSpec::Native {
                    step: STAGED_SINGLE.to_owned(),
                    skip_rest_on_error: false,
                    error_scope: "pass".to_owned(),
                },
            ],
        )
    };
    (bound, segments, vec![format!("{STAGED_GROUP}:{reason}")])
}

#[test]
fn hub_ineligible_cohort_records_one_refusal() {
    for all_ineligible in [true, false] {
        let (registry, mut entries) = staged_fixture(false, Some(probe_native));
        entries[0].hub_only = all_ineligible;
        entries[1].hub_only = true;
        super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), false);
        assert_eq!(
            staged_state(&registry),
            refused_staged_state("cohort_incomplete", false),
            "hub selection: all_ineligible={all_ineligible}"
        );
    }
}

#[test]
fn family_ineligible_cohort_records_one_refusal() {
    for all_ineligible in [true, false] {
        let (registry, mut entries) = staged_fixture(false, Some(probe_native));
        entries[0].family = all_ineligible.then_some(FAMILY);
        entries[1].family = Some(FAMILY);
        super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
        assert_eq!(
            staged_state(&registry),
            refused_staged_state("cohort_incomplete", false),
            "family selection: all_ineligible={all_ineligible}"
        );
    }
}

#[test]
fn repeated_cohort_member_key_is_refused() {
    let (registry, mut entries) = staged_fixture(false, Some(probe_native));
    entries.insert(
        1,
        NativeEntry::existing(STAGED_GROUP, STAGED_A, None, false, probe_native)
            .cohort(STAGED_KEYS),
    );
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    assert_eq!(
        staged_state(&registry),
        refused_staged_state("cohort_invalid", false)
    );
}

#[test]
fn cohort_member_under_wrong_group_is_refused() {
    let (registry, mut entries) = staged_fixture(false, Some(probe_native));
    entries[1].group = "probe-wrong-group";
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    assert_eq!(
        staged_state(&registry),
        refused_staged_state("cohort_invalid", false)
    );
}

#[test]
fn singleton_in_atomic_row_is_refused() {
    let (registry, mut entries) = staged_fixture(false, Some(probe_native));
    entries[0].cohort = Some(crate::periodic::natives::CohortPolicy::AtomicRow);
    entries[1].cohort = Some(crate::periodic::natives::CohortPolicy::AtomicRow);
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    assert_eq!(
        staged_state(&registry),
        refused_staged_state("cohort_invalid", true)
    );
}

#[test]
fn cohort_with_two_ready_owners_is_refused() {
    let (registry, mut entries) = staged_fixture(false, Some(probe_native));
    entries[0].ready = Some(|_| true);
    entries[1].ready = Some(|_| false);
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    assert_eq!(
        staged_state(&registry),
        refused_staged_state("cohort_invalid", false)
    );
}

#[test]
fn cohort_with_two_cadence_owners_is_refused() {
    let (registry, mut entries) = staged_fixture(false, Some(probe_native));
    entries[0].cadence = Some(|_| (Duration::from_secs(1), None));
    entries[1].cadence = Some(|_| (Duration::from_secs(2), None));
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    assert_eq!(
        staged_state(&registry),
        refused_staged_state("cohort_invalid", false)
    );
}

#[test]
fn cohort_binding_after_start_is_refused() {
    let (registry, mut entries) = staged_fixture(false, Some(probe_native));
    entries.truncate(2); // No independent registration; the whole declared row remains Python.
    registry.close_bindings();
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    assert_eq!(
        staged_state(&registry),
        refused_staged_state("cohort_started", true)
    );
}

#[test]
fn cohort_failed_preflight_records_invalid() {
    let (registry, entries) = staged_fixture(false, Some(probe_native));
    registry
        .bind_native(STAGED_B, probe_native(&unused()).expect("probe constructs"))
        .expect("fixture member binds before the staged pass");
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    assert_eq!(
        staged_state(&registry),
        (
            vec![STAGED_B.to_owned(), STAGED_SINGLE.to_owned()],
            vec![
                SegmentSpec::Python {
                    steps: vec![STAGED_A.to_owned()]
                },
                SegmentSpec::Native {
                    step: STAGED_B.to_owned(),
                    skip_rest_on_error: false,
                    error_scope: "pass".to_owned()
                },
                SegmentSpec::Native {
                    step: STAGED_SINGLE.to_owned(),
                    skip_rest_on_error: false,
                    error_scope: "pass".to_owned()
                },
            ],
            vec![format!("{STAGED_GROUP}:cohort_invalid")],
        )
    );
}

#[test]
fn empty_cohort_list_is_invalid() {
    let (registry, mut entries) = staged_fixture(false, Some(probe_native));
    for entry in &mut entries[..2] {
        entry.cohort = Some(crate::periodic::natives::CohortPolicy::Members(&[]));
    }
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    assert_eq!(
        staged_state(&registry),
        refused_staged_state("cohort_invalid", false)
    );
}

const STAGED_OTHER_ROW: &str = "probe-staged-other-row";
const CROSS_ROW_KEYS: &[(&str, &str)] = &[(STAGED_GROUP, STAGED_A), (STAGED_OTHER_ROW, STAGED_B)];

#[test]
fn cohort_list_across_rows_is_invalid() {
    let mut first = python_group(STAGED_GROUP, Vec::new());
    first.segments = vec![SegmentSpec::Python {
        steps: vec![STAGED_A.to_owned()],
    }];
    let mut second = python_group(STAGED_OTHER_ROW, Vec::new());
    second.segments = vec![SegmentSpec::Python {
        steps: vec![STAGED_B.to_owned()],
    }];
    let original = vec![first, second];
    let registry = Registry::new(original.clone());
    let entries = [
        NativeEntry::existing(STAGED_GROUP, STAGED_A, None, false, probe_native)
            .cohort(CROSS_ROW_KEYS),
        NativeEntry::existing(STAGED_OTHER_ROW, STAGED_B, None, false, probe_native)
            .cohort(CROSS_ROW_KEYS),
    ];
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    assert_eq!(
        (
            registry.bound_natives(),
            registry.groups(),
            registry.statuses().refused_bindings
        ),
        (
            Vec::<String>::new(),
            original,
            vec![format!("{STAGED_GROUP}:cohort_invalid")]
        )
    );
}

const ABSENT_STEP: &str = "probe-absent-step";
const ABSENT_STEP_KEYS: &[(&str, &str)] = &[(STAGED_GROUP, STAGED_A), (STAGED_GROUP, ABSENT_STEP)];

#[test]
fn cohort_list_names_step_its_row_lacks() {
    let (registry, mut entries) = staged_fixture(false, None);
    entries[0].cohort = Some(crate::periodic::natives::CohortPolicy::Members(
        ABSENT_STEP_KEYS,
    ));
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    assert_eq!(
        staged_state(&registry),
        refused_staged_state("cohort_invalid", false)
    );
}

const ABSENT_ROW: &str = "probe-absent-row";
const ABSENT_ROW_KEYS: &[(&str, &str)] = &[(ABSENT_ROW, STAGED_A), (ABSENT_ROW, STAGED_B)];

#[test]
fn cohort_list_names_absent_row() {
    let (registry, mut entries) = staged_fixture(false, Some(probe_native));
    for entry in &mut entries[..2] {
        entry.group = ABSENT_ROW;
        entry.cohort = Some(crate::periodic::natives::CohortPolicy::Members(
            ABSENT_ROW_KEYS,
        ));
    }
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    let mut expected = refused_staged_state("cohort_invalid", false);
    expected.2 = vec![format!("{ABSENT_ROW}:cohort_invalid")];
    assert_eq!(staged_state(&registry), expected);
}

const OVERLAP_KEYS: &[(&str, &str)] = &[(STAGED_GROUP, STAGED_B), (STAGED_GROUP, STAGED_SINGLE)];

#[test]
fn overlapping_cohorts_are_both_invalid() {
    let (registry, mut entries) = staged_fixture(false, Some(probe_native));
    entries[2].cohort = Some(crate::periodic::natives::CohortPolicy::Members(
        OVERLAP_KEYS,
    ));
    entries.push(
        NativeEntry::existing(STAGED_GROUP, STAGED_B, None, false, probe_native)
            .cohort(OVERLAP_KEYS),
    );
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    let mut expected = refused_staged_state("cohort_invalid", true);
    expected.2.push(format!("{STAGED_GROUP}:cohort_invalid"));
    assert_eq!(staged_state(&registry), expected);
}

#[test]
fn singleton_absent_from_declared_row_is_refused() {
    let (registry, _) = staged_fixture(true, Some(probe_native));
    let original = registry.groups();
    // Both row and step exist, but not as this (group, step) pair.
    let entries = [NativeEntry::existing(
        STAGED_GROUP,
        STAGED_SINGLE,
        None,
        false,
        probe_native,
    )];
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    assert_eq!(
        (
            registry.bound_natives(),
            registry.groups(),
            registry.statuses().refused_bindings
        ),
        (
            Vec::<String>::new(),
            original,
            vec![STAGED_SINGLE.to_owned()]
        )
    );
}

const STAGED_INDEPENDENT: &str = "probe-staged-independent";
const THIRD_MEMBER_KEYS: &[(&str, &str)] = &[(STAGED_GROUP, STAGED_SINGLE)];

/// Either declarer may be independent or a separately declared cohort. The fourth
/// registration declares neither setting and must bind even when the others conflict.
fn row_setting_fixture(
    first_is_cohort: bool,
    third_is_cohort: bool,
) -> (Registry, Vec<NativeEntry>) {
    let (base, mut entries) = staged_fixture(false, Some(probe_native));
    let mut groups = base.groups();
    let SegmentSpec::Python { steps } = &mut groups[0].segments[0] else {
        panic!("fixture row is Python")
    };
    steps.push(STAGED_INDEPENDENT.to_owned());
    if !first_is_cohort {
        entries[0].cohort = None;
        entries[1].cohort = None;
    }
    if third_is_cohort {
        entries[2].cohort = Some(crate::periodic::natives::CohortPolicy::Members(
            THIRD_MEMBER_KEYS,
        ));
    }
    entries.push(NativeEntry::existing(
        STAGED_GROUP,
        STAGED_INDEPENDENT,
        None,
        false,
        probe_native,
    ));
    (Registry::new(groups), entries)
}

fn row_setting_state(registry: &Registry) -> (Vec<String>, Vec<SegmentSpec>, Vec<String>) {
    let mut state = staged_state(registry);
    state.2.sort();
    state
}

fn refused_row_setting_state(
    first_is_cohort: bool,
    third_is_cohort: bool,
) -> (Vec<String>, Vec<SegmentSpec>, Vec<String>) {
    let refusal = |is_cohort, step: &str| {
        if is_cohort {
            format!("{STAGED_GROUP}:cohort_invalid")
        } else {
            step.to_owned()
        }
    };
    let mut reasons = vec![
        refusal(first_is_cohort, STAGED_A),
        refusal(third_is_cohort, STAGED_SINGLE),
    ];
    reasons.sort();
    let native = |step: &str| SegmentSpec::Native {
        step: step.to_owned(),
        skip_rest_on_error: false,
        error_scope: "pass".to_owned(),
    };
    let python = |steps: &[&str]| SegmentSpec::Python {
        steps: steps.iter().map(|step| (*step).to_owned()).collect(),
    };
    let (bound, segments) = if first_is_cohort {
        (
            vec![STAGED_INDEPENDENT.to_owned()],
            vec![
                python(&[STAGED_A, STAGED_B, STAGED_SINGLE]),
                native(STAGED_INDEPENDENT),
            ],
        )
    } else {
        (
            vec![STAGED_B.to_owned(), STAGED_INDEPENDENT.to_owned()],
            vec![
                python(&[STAGED_A]),
                native(STAGED_B),
                python(&[STAGED_SINGLE]),
                native(STAGED_INDEPENDENT),
            ],
        )
    };
    (bound, segments, reasons)
}

#[test]
fn row_with_conflicting_ready_owners_refuses_all_declarers() {
    for first_is_cohort in [true, false] {
        for third_is_cohort in [false, true] {
            for reverse in [false, true] {
                let (registry, mut entries) = row_setting_fixture(first_is_cohort, third_is_cohort);
                entries[0].ready = Some(|_| true);
                entries[2].ready = Some(|_| false);
                if reverse {
                    entries.reverse();
                }
                super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
                assert_eq!(
                    row_setting_state(&registry),
                    refused_row_setting_state(first_is_cohort, third_is_cohort),
                    "first_is_cohort={first_is_cohort}, third_is_cohort={third_is_cohort}, reverse={reverse}"
                );
            }
        }
    }
}

#[test]
fn row_with_conflicting_cadence_owners_refuses_all_declarers() {
    for first_is_cohort in [true, false] {
        for third_is_cohort in [false, true] {
            for reverse in [false, true] {
                let (registry, mut entries) = row_setting_fixture(first_is_cohort, third_is_cohort);
                entries[0].cadence = Some(|_| (Duration::from_secs(1), None));
                entries[2].cadence = Some(|_| (Duration::from_secs(2), None));
                if reverse {
                    entries.reverse();
                }
                super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
                assert_eq!(
                    row_setting_state(&registry),
                    refused_row_setting_state(first_is_cohort, third_is_cohort),
                    "first_is_cohort={first_is_cohort}, third_is_cohort={third_is_cohort}, reverse={reverse}"
                );
            }
        }
    }
}

#[test]
fn a_family_gated_native_binds_when_its_family_runs_native() {
    let (registry, entries) = gated_lease();
    let families = super::native_families(&[gobby_core::family::lifecycle::ActivationEntry {
        family: &GATED_FAMILY,
        backend: gobby_core::bootstrap::RouteBackend::Native,
    }]);
    super::bind_natives(&registry, &entries, &unused(), &families, true);
    assert_eq!(
        registry.bound_natives(),
        [NATIVE_STEP.to_owned(), UNGATED_STEP.to_owned()]
    );
}

#[test]
fn a_hub_only_native_binds_on_a_hub_and_stays_with_the_worker_on_a_node() {
    for (hub, bound) in [
        (true, vec![NATIVE_STEP.to_owned(), UNGATED_STEP.to_owned()]),
        (false, vec![UNGATED_STEP.to_owned()]),
    ] {
        let (registry, mut entries) = gated_lease();
        entries[0].hub_only = true;
        let families = super::native_families(&[gobby_core::family::lifecycle::ActivationEntry {
            family: &GATED_FAMILY,
            backend: gobby_core::bootstrap::RouteBackend::Native,
        }]);
        super::bind_natives(&registry, &entries, &unused(), &families, hub);
        assert_eq!(registry.bound_natives(), bound, "hub {hub}");
    }
}

#[test]
fn a_family_gated_native_stays_with_the_worker_under_proxy_and_compare() {
    for backend in [
        gobby_core::bootstrap::RouteBackend::Proxy,
        gobby_core::bootstrap::RouteBackend::Compare,
    ] {
        let (registry, entries) = gated_lease();
        let families = super::native_families(&[gobby_core::family::lifecycle::ActivationEntry {
            family: &GATED_FAMILY,
            backend,
        }]);
        super::bind_natives(&registry, &entries, &unused(), &families, true);
        // Admission schedules only bound natives, so the worker keeps the gated step.
        assert_eq!(
            registry.bound_natives(),
            [UNGATED_STEP.to_owned()],
            "{backend:?}"
        );
    }
}

#[tokio::test]
async fn skills_retention_replaces_one_worker_slot_only_on_database_owner() {
    use gobby_core::write_fence::WriteFence;

    const STEP: &str = "skill-retention-purge";
    const DATABASE_URL: &str = "postgresql://127.0.0.1:1/skills_retention_fixture";
    let home = tempfile::tempdir().expect("an isolated retention bootstrap directory");
    let fence = WriteFence::new("skills-retention-fixture", 1);
    let pool = crate::native_pools::build_serve(DATABASE_URL)
        .expect("construct a lazy fixture pool")
        .with_fence(fence.clone());
    let family = construct::family(home.path(), false, Some(Arc::new(pool)));

    for (mode, bootstrap, native, expected_bindings) in [
        (
            "default hub",
            "datastore_mode: local\nhub: true\n",
            false,
            0,
        ),
        ("selected node", NODE_BOOTSTRAP, true, 0),
        (
            "selected hub",
            "datastore_mode: local\nhub: true\n",
            true,
            1,
        ),
        (
            "selected standalone",
            "datastore_mode: local\nhub: false\n",
            true,
            1,
        ),
    ] {
        std::fs::write(
            home.path().join("bootstrap.yaml"),
            format!("{bootstrap}database_url: {DATABASE_URL}\n"),
        )
        .expect("write the isolated retention bootstrap");
        let families: BTreeSet<_> = native.then_some("skills").into_iter().collect();
        let (registry, _) = super::daemon_lease(
            home.path(),
            NATIVE_STEPS,
            &families,
            Some(&fence),
            Some(&family),
            false,
            None,
        );
        let rows: Vec<_> = registry
            .groups()
            .into_iter()
            .filter(|row| row.group == STEP)
            .collect();
        let [row] = rows.as_slice() else {
            panic!(
                "expected one Skills retention row in {mode}, got {}",
                rows.len()
            );
        };
        assert!(row.hub_only);
        assert_eq!(row.cadence.first_run, Duration::from_secs(71));
        assert_eq!(row.cadence.next, Duration::from_secs(86_400));
        assert_eq!(
            registry
                .bound_natives()
                .iter()
                .filter(|step| *step == STEP)
                .count(),
            expected_bindings,
            "Skills retention owner in {mode}",
        );
        match row.segments.as_slice() {
            [SegmentSpec::Python { steps }] if expected_bindings == 0 => {
                assert_eq!(steps, &[STEP], "worker slot in {mode}");
            }
            [SegmentSpec::Native { step, .. }] if expected_bindings == 1 => {
                assert_eq!(step, STEP, "native slot in {mode}");
            }
            segments => panic!("unexpected Skills retention slots in {mode}: {segments:?}"),
        }
    }
}

#[tokio::test]
async fn tpl_retention_lease_keeps_the_worker_step_unless_native_on_a_hub() {
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::write_fence::WriteFence;

    const DATABASE_URL: &str = "postgresql://127.0.0.1:1/retention_test";
    let home = tempfile::tempdir().expect("a temporary bootstrap directory");
    for (mode, backend, expected) in [
        ("node", RouteBackend::Native, false),
        ("hub", RouteBackend::Proxy, false),
        ("hub", RouteBackend::Compare, false),
        ("hub", RouteBackend::Native, true),
    ] {
        let mode_fields = if mode == "node" {
            "datastore_mode: remote\nhub_daemon_url: https://example.invalid"
        } else {
            "datastore_mode: local\nhub: true"
        };
        std::fs::write(
            home.path().join("bootstrap.yaml"),
            format!("{mode_fields}\ndatabase_url: {DATABASE_URL}\n"),
        )
        .expect("write the isolated bootstrap");
        let families = if backend == RouteBackend::Native {
            BTreeSet::from(["templates"])
        } else {
            BTreeSet::new()
        };
        let fence = expected.then(|| WriteFence::new("retention-fixture", 1));
        let family = fence.as_ref().map(|fence| {
            let pool = crate::native_pools::build_serve(DATABASE_URL)
                .expect("construct a lazy shared pool")
                .with_fence(fence.clone());
            construct::family(home.path(), false, Some(Arc::new(pool)))
        });
        let (registry, deps) = super::daemon_lease(
            home.path(),
            NATIVE_STEPS,
            &families,
            fence.as_ref(),
            family.as_ref(),
            false,
            None,
        );
        assert_eq!(deps.hub, mode == "hub", "read the bootstrap mode");
        assert_eq!(
            registry
                .bound_natives()
                .iter()
                .any(|step| step == "soft-deleted-definition-purge"),
            expected,
            "unexpected purge availability in {mode} {backend:?}",
        );
    }
}

static RUNTIME_FAMILY: NamedFamily = NamedFamily("runtime");
const LEASE_DATABASE_URL: &str = "postgresql://lease-test@127.0.0.1:1/lease_test";
const HUB_BOOTSTRAP: &str = "";
const NODE_BOOTSTRAP: &str = "datastore_mode: remote\nhub_daemon_url: http://127.0.0.1:1\n";

/// A home whose bootstrap names `LEASE_DATABASE_URL`, in the mode `mode` sets.
fn lease_home(mode: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("a temporary home");
    std::fs::write(
        home.path().join("bootstrap.yaml"),
        format!("{mode}database_url: {LEASE_DATABASE_URL}\n"),
    )
    .expect("the bootstrap file");
    home
}

/// The sessions steps that bind together on a hub or standalone lease whose sessions family
/// is Native: the five expiry steps and transcript processing.
const SESSION_HUB_STEPS: [&str; 6] = [
    "idle-inactive-sessions",
    "expire-orphaned-handoffs",
    "expire-stale-sessions",
    "expire-empty-sessions",
    "prune-empty-sessions",
    "transcript-processing",
];

fn assert_session_hub_bindings(registry: &Registry, expected: bool, case: &str) {
    let bound = registry.bound_natives();
    assert!(
        bound.iter().all(|step| step != "expired-session-variables"),
        "{case}: expired-session-variables must stay unbound"
    );
    for step in SESSION_HUB_STEPS {
        assert_eq!(
            bound.iter().any(|name| name == step),
            expected,
            "{case}: native binding for {step}"
        );
    }
}

#[tokio::test]
async fn job_runs_only_when_native_and_single_owner() {
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::family::lifecycle::ActivationEntry;

    static SESSIONS: NamedFamily = NamedFamily("sessions");
    let home = lease_home("datastore_mode: local\nhub: true\n");
    let family = construct::family(home.path(), false, None);
    for backend in [
        RouteBackend::Proxy,
        RouteBackend::Compare,
        RouteBackend::Native,
    ] {
        let families = super::native_families(&[ActivationEntry {
            family: &SESSIONS,
            backend,
        }]);
        let (registry, deps) = super::daemon_lease(
            home.path(),
            NATIVE_STEPS,
            &families,
            None,
            Some(&family),
            false,
            None,
        );
        assert!(deps.hub, "read the hub bootstrap");
        assert_session_hub_bindings(
            &registry,
            backend == RouteBackend::Native,
            &format!("{backend:?}"),
        );
    }
}

#[tokio::test]
async fn sessions_expiry_binds_on_hub_and_standalone_not_node() {
    let families = BTreeSet::from(["sessions"]);
    for (mode, bootstrap, expected_hub) in [
        (RunMode::Node, NODE_BOOTSTRAP, false),
        (RunMode::Hub, "datastore_mode: local\nhub: true\n", true),
        (
            RunMode::Standalone,
            "datastore_mode: local\nhub: false\n",
            true,
        ),
    ] {
        let home = lease_home(bootstrap);
        let configured = gobby_core::bootstrap::read_hub_database_bootstrap_file(
            &home.path().join("bootstrap.yaml"),
        )
        .expect("read the isolated bootstrap")
        .expect("the bootstrap exists");
        assert_eq!(configured.mode, mode);
        let family = construct::family(home.path(), false, None);
        let (registry, deps) = super::daemon_lease(
            home.path(),
            NATIVE_STEPS,
            &families,
            None,
            Some(&family),
            false,
            None,
        );
        assert_eq!(deps.hub, expected_hub, "admission for {mode:?}");
        assert_session_hub_bindings(&registry, expected_hub, &format!("{mode:?}"));
    }
}

#[tokio::test]
async fn sessions_expiry_stays_unbound_without_family_context() {
    let home = lease_home("datastore_mode: local\nhub: true\n");
    let families = BTreeSet::from(["sessions"]);
    let (registry, deps) = super::daemon_lease(
        home.path(),
        NATIVE_STEPS,
        &families,
        None,
        None,
        false,
        None,
    );
    assert!(deps.hub, "read the hub bootstrap");
    assert_session_hub_bindings(&registry, false, "no family context");
}

/// Whether the daemon's own lease under `mode` is a hub, and whether it binds the credential
/// rotation while the runtime family runs `backend`.
fn rotation_lease(mode: &str, backend: gobby_core::bootstrap::RouteBackend) -> (bool, bool) {
    let home = lease_home(mode);
    let families = super::native_families(&[gobby_core::family::lifecycle::ActivationEntry {
        family: &RUNTIME_FAMILY,
        backend,
    }]);
    let (registry, deps) = super::daemon_lease(
        home.path(),
        NATIVE_STEPS,
        &families,
        None,
        None,
        false,
        None,
    );
    assert!(
        registry.groups().iter().any(|spec| {
            spec.group == "agent-monitor"
                && spec.native_error_rule(ROTATION_STEP) == Some((true, "reconcile-callback"))
        }),
        "the agent monitor's table has a native rotation step with Python's error rule"
    );
    let bound = registry
        .bound_natives()
        .iter()
        .any(|step| step == ROTATION_STEP);
    (deps.hub, bound)
}

#[test]
fn credential_rotation_unbound_under_proxy() {
    let backend = gobby_core::bootstrap::RouteBackend::Proxy;
    assert_eq!(rotation_lease(HUB_BOOTSTRAP, backend), (true, false));
    assert_eq!(rotation_lease(NODE_BOOTSTRAP, backend), (false, false));
}

#[test]
fn credential_rotation_unbound_under_compare() {
    let backend = gobby_core::bootstrap::RouteBackend::Compare;
    assert_eq!(rotation_lease(HUB_BOOTSTRAP, backend), (true, false));
    assert_eq!(rotation_lease(NODE_BOOTSTRAP, backend), (false, false));
}

#[test]
fn loop_progress_cleanup_replaces_python_only_for_elected_hub_sessions() {
    use gobby_core::postgres_pool::{Pool, PoolSettings};

    let pool = Arc::new(
        Pool::build(
            LEASE_DATABASE_URL,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-loop-progress-cleanup-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("lazy serve pool"),
    );
    let step = crate::periodic::natives::LOOP_PROGRESS_CLEANUP;
    for (mode, elected, available, native) in [
        (HUB_BOOTSTRAP, true, true, true),
        (HUB_BOOTSTRAP, false, true, false),
        (HUB_BOOTSTRAP, true, false, false),
        (NODE_BOOTSTRAP, true, true, false),
    ] {
        let home = lease_home(mode);
        let families = if elected {
            BTreeSet::from(["sessions"])
        } else {
            BTreeSet::new()
        };
        let family = construct::family(home.path(), false, available.then(|| Arc::clone(&pool)));
        let (registry, _) = super::daemon_lease(
            home.path(),
            NATIVE_STEPS,
            &families,
            None,
            Some(&family),
            false,
            None,
        );
        let groups = registry.groups();
        let group = groups
            .iter()
            .find(|group| group.group == step)
            .expect("loop progress cleanup group");
        let segment = if native {
            SegmentSpec::Native {
                step: step.to_owned(),
                skip_rest_on_error: false,
                error_scope: "pass".to_owned(),
            }
        } else {
            SegmentSpec::Python {
                steps: vec![step.to_owned()],
            }
        };
        assert_eq!(group.segments, [segment]);
        assert_eq!(
            registry.bound_natives().iter().any(|name| name == step),
            native
        );
        assert_eq!(group.cadence.first_run, Duration::ZERO);
        assert_eq!(group.cadence.next, Duration::from_secs(86_400));
    }
}

#[test]
fn credential_rotation_binds_under_native_on_hub_and_node() {
    let backend = gobby_core::bootstrap::RouteBackend::Native;
    assert_eq!(rotation_lease(HUB_BOOTSTRAP, backend), (true, true));
    assert_eq!(rotation_lease(NODE_BOOTSTRAP, backend), (false, true));
}

#[test]
fn native_context_carries_lease_home() {
    static SEEN: Mutex<Option<(String, PathBuf)>> = Mutex::new(None);
    fn recording(context: &NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>> {
        *lock(&SEEN) = Some((context.database_url.to_owned(), context.home.to_owned()));
        probe_native(context)
    }
    let home = lease_home(HUB_BOOTSTRAP);
    let entries = [NativeEntry::generation(
        NATIVE_GROUP,
        NATIVE_STEP,
        None,
        false,
        native_group,
        recording,
    )];
    let _ = super::daemon_lease(
        home.path(),
        &entries,
        &BTreeSet::new(),
        None,
        None,
        false,
        None,
    );
    assert_eq!(
        lock(&SEEN).take(),
        Some((LEASE_DATABASE_URL.to_owned(), home.path().to_owned()))
    );
}

#[test]
fn native_context_carries_lease_fence() {
    use gobby_core::write_fence::WriteFence;
    static SEEN: Mutex<Option<WriteFence>> = Mutex::new(None);
    fn recording(context: &NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>> {
        *lock(&SEEN) = context.fence.cloned();
        probe_native(context)
    }
    let home = lease_home(HUB_BOOTSTRAP);
    let entries = [NativeEntry::generation(
        NATIVE_GROUP,
        NATIVE_STEP,
        None,
        false,
        native_group,
        recording,
    )];
    let fence = WriteFence::new("fedcba9876543210", 42);
    let _ = super::daemon_lease(
        home.path(),
        &entries,
        &BTreeSet::new(),
        Some(&fence),
        None,
        false,
        None,
    );
    assert_eq!(lock(&SEEN).take(), Some(fence));
}

/// R48, reshaped under C: the set is in the context before any constructor runs, so a step
/// built from a lease's context sees that lease's family set, and a second lease with another
/// set gives its steps that set (23402's lease X / lease Y).
#[test]
fn r48_native_context_carries_the_lease_family_set() {
    static SEEN: Mutex<Vec<Option<BTreeSet<&'static str>>>> = Mutex::new(Vec::new());
    fn recording(context: &NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>> {
        lock(&SEEN).push(context.native_families.cloned());
        probe_native(context)
    }
    let entries = [NativeEntry::generation(
        NATIVE_GROUP,
        NATIVE_STEP,
        None,
        false,
        native_group,
        recording,
    )];
    let lease_x: BTreeSet<&'static str> = ["agents", "tasks"].into_iter().collect();
    let lease_y: BTreeSet<&'static str> = ["tasks"].into_iter().collect();
    for set in [&lease_x, &lease_y] {
        let home = lease_home(HUB_BOOTSTRAP);
        let _ = super::daemon_lease(home.path(), &entries, set, None, None, false, None);
    }
    assert_eq!(
        std::mem::take(&mut *lock(&SEEN)),
        [Some(lease_x), Some(lease_y)],
        "each lease's steps are built from a context carrying that lease's own family set"
    );
}

#[test]
fn spec_declared_row_admits_only_its_declaring_entry() {
    const BORROWED_STEP: &str = "probe-borrowed-step";
    static BUILT: AtomicBool = AtomicBool::new(false);
    fn declaring_group() -> GroupSpec {
        let mut declared = native_group();
        declared.segments.push(SegmentSpec::Native {
            step: BORROWED_STEP.to_owned(),
            skip_rest_on_error: false,
            error_scope: "pass".to_owned(),
        });
        declared
    }
    fn borrowing(context: &NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>> {
        BUILT.store(true, Ordering::SeqCst);
        probe_native(context)
    }
    let registry = Registry::new(Vec::new());
    let entries = [
        NativeEntry::generation(
            NATIVE_GROUP,
            NATIVE_STEP,
            None,
            false,
            declaring_group,
            probe_native,
        ),
        NativeEntry::existing(NATIVE_GROUP, BORROWED_STEP, None, false, borrowing),
    ];
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    assert_eq!(
        (
            registry.statuses().refused_bindings,
            BUILT.load(Ordering::SeqCst)
        ),
        (vec![BORROWED_STEP.to_owned()], false),
        "only the entry whose spec declares the row may use it; any other entry gets the \
         table-only refusal before construction"
    );
}
#[test]
fn table_row_outranks_an_entrys_own_spec_row() {
    const UNDECLARED_STEP: &str = "probe-undeclared-step";
    static BUILT: AtomicBool = AtomicBool::new(false);
    fn contradicting_group() -> GroupSpec {
        let mut declared = native_group();
        declared.segments.push(SegmentSpec::Native {
            step: UNDECLARED_STEP.to_owned(),
            skip_rest_on_error: false,
            error_scope: "pass".to_owned(),
        });
        declared
    }
    fn recording(context: &NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>> {
        BUILT.store(true, Ordering::SeqCst);
        probe_native(context)
    }
    let registry = Registry::new(vec![native_group()]);
    let entries = [NativeEntry::generation(
        NATIVE_GROUP,
        UNDECLARED_STEP,
        None,
        false,
        contradicting_group,
        recording,
    )];
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    assert_eq!(
        (
            registry.statuses().refused_bindings,
            BUILT.load(Ordering::SeqCst)
        ),
        (vec![UNDECLARED_STEP.to_owned()], false),
        "a table row for the group keeps its refusal whatever the entry's own spec declares"
    );
}

/// A simulated worker with a one-step row. The schedule reply is the partition the
/// worker would build from the generation's expected advertised ownership.
struct SingletonReadinessWorker {
    native: bool,
    starts: AtomicUsize,
}

impl crate::periodic::WorkerPort for SingletonReadinessWorker {
    fn request(&self, request: crate::periodic::PeriodicRequest) -> crate::periodic::PortFuture {
        use crate::periodic::{Delivered, PeriodicRequest};
        let reply = match request {
            PeriodicRequest::Schedule { .. } => {
                let segment = if self.native {
                    json!({"segment": 0, "kind": "native", "step": STAGED_SINGLE})
                } else {
                    json!({"segment": 0, "kind": "python"})
                };
                json!({"groups": [{
                    "group": STAGED_GROUP, "first_run_ms": 0, "segments": [segment]
                }]})
            }
            PeriodicRequest::Start { .. } => {
                self.starts.fetch_add(1, Ordering::SeqCst);
                json!({"status": "started", "start_wait_ms": 0})
            }
            PeriodicRequest::Poll { segment, .. } => json!({
                "status": "finished", "segment": segment, "ok": true, "error": null,
                "elapsed_ms": 0, "next_delay_ms": 3_600_000, "skip_rest": false,
                "timed_out": false
            }),
        };
        Box::pin(async move {
            Ok(Delivered {
                reply,
                dispatched_at: Instant::now(),
                received_at: Instant::now(),
            })
        })
    }
}

#[tokio::test(start_paused = true)]
async fn singleton_ready_receipt_gates_its_own_step_per_generation() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let mut row = python_group(STAGED_GROUP, Vec::new());
    row.segments = vec![SegmentSpec::Python {
        steps: vec![STAGED_SINGLE.to_owned()],
    }];
    let registry = Arc::new(Registry::new(vec![row]));
    let entry = NativeEntry::existing(STAGED_GROUP, STAGED_SINGLE, None, false, probe_native)
        .ready(|generation| generation == 2);
    super::bind_natives(&registry, &[entry], &unused(), &BTreeSet::new(), true);
    assert_eq!(registry.bound_natives(), [STAGED_SINGLE]);
    assert!(registry.statuses().refused_bindings.is_empty());
    let handle = crate::periodic::start(RunnerMode::Rust, Arc::clone(&registry), HUB)
        .expect("start the driver");
    let mut observed = Vec::new();
    for (generation, native) in [(1, false), (2, true)] {
        let worker = Arc::new(SingletonReadinessWorker {
            native,
            starts: AtomicUsize::new(0),
        });
        handle.attach(crate::periodic::Attachment {
            generation,
            port: worker.clone(),
            succeeded: BTreeSet::new(),
            owner_proof: None,
            held: BTreeMap::new(),
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        let statuses = registry.statuses();
        let row = statuses.group(STAGED_GROUP).expect("fixture row");
        observed.push((
            registry.advertised_natives(generation),
            worker.starts.load(Ordering::SeqCst),
            row.enabled,
            row.last_result.as_ref().map(|result| result.ok),
        ));
    }
    handle.drain().await;
    assert_eq!(
        observed,
        [
            (vec![], 1, true, Some(true)),
            (vec![STAGED_SINGLE.to_owned()], 0, true, Some(true)),
        ],
    );
}

#[test]
fn ready_receipt_gates_only_its_members_cohort_not_a_second_cohort() {
    const OTHER_KEYS: &[(&str, &str)] = &[
        (STAGED_GROUP, STAGED_SINGLE),
        (STAGED_GROUP, STAGED_INDEPENDENT),
    ];
    for reverse in [false, true] {
        let (registry, mut entries) = row_setting_fixture(true, false);
        entries[0].ready = Some(|generation| generation == 2);
        entries[2].cohort = Some(crate::periodic::natives::CohortPolicy::Members(OTHER_KEYS));
        entries[3].cohort = Some(crate::periodic::natives::CohortPolicy::Members(OTHER_KEYS));
        if reverse {
            entries.reverse();
        }
        super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
        let all = [STAGED_A, STAGED_B, STAGED_SINGLE, STAGED_INDEPENDENT];
        assert_eq!(registry.bound_natives(), all);
        assert!(registry.statuses().refused_bindings.is_empty());
        assert_eq!(
            [1, 2, 3].map(|generation| registry.advertised_natives(generation)),
            [
                [STAGED_SINGLE, STAGED_INDEPENDENT]
                    .map(str::to_owned)
                    .to_vec(),
                all.map(str::to_owned).to_vec(),
                [STAGED_SINGLE, STAGED_INDEPENDENT]
                    .map(str::to_owned)
                    .to_vec(),
            ],
            "the readiness owner is the first cohort in either registration order"
        );
    }
}

#[test]
fn ready_cohort_keeps_independent_singleton_advertised() {
    // CONTROL: a non-cohort sibling in the same row remains eligible in every generation.
    let (registry, mut entries) = staged_fixture(false, Some(probe_native));
    entries[0].ready = Some(|generation| generation == 2);
    super::bind_natives(&registry, &entries, &unused(), &BTreeSet::new(), true);
    let all = [STAGED_A, STAGED_B, STAGED_SINGLE];
    assert_eq!(registry.bound_natives(), all);
    assert!(registry.statuses().refused_bindings.is_empty());
    assert_eq!(
        [1, 2, 3].map(|generation| registry.advertised_natives(generation)),
        [
            vec![STAGED_SINGLE.to_owned()],
            all.map(str::to_owned).to_vec(),
            vec![STAGED_SINGLE.to_owned()],
        ],
    );
}

const PROBE_CUT: &str = "probe-cut";

fn fixture_cut_active(id: &str, context: &NativeContext<'_>) -> bool {
    // Only a synthetic startup locator is inspected, never any connection information.
    id == PROBE_CUT && context.home == Path::new("/probe-cut-active")
}

fn cut_worker_row(cut: Option<&'static str>, active_context: bool) -> Registry {
    let mut row = python_group(STAGED_GROUP, Vec::new());
    row.segments = vec![SegmentSpec::Python {
        steps: vec![STAGED_SINGLE.to_owned()],
    }];
    let registry = Registry::new(vec![row]);
    let entry = NativeEntry::existing(
        STAGED_GROUP,
        STAGED_SINGLE,
        Some(GATED_FAMILY.0),
        false,
        probe_native,
    );
    let entry = match cut {
        Some(id) => entry.cut(id, fixture_cut_active),
        None => entry,
    };
    let mut context = unused();
    context.home = if active_context {
        Path::new("/probe-cut-active")
    } else {
        Path::new("/probe-cut-inactive")
    };
    super::bind_natives(
        &registry,
        &[entry],
        &context,
        &BTreeSet::from([GATED_FAMILY.0]),
        true,
    );
    registry
}

fn cut_row_state(registry: &Registry) -> (Vec<String>, Vec<SegmentSpec>) {
    (
        registry.bound_natives(),
        registry.groups()[0].segments.clone(),
    )
}

fn python_cut_row() -> (Vec<String>, Vec<SegmentSpec>) {
    (
        Vec::new(),
        vec![SegmentSpec::Python {
            steps: vec![STAGED_SINGLE.to_owned()],
        }],
    )
}

#[test]
fn claim_sweep_binds_only_for_native_tasks_on_hub() {
    use crate::periodic::claim_sweep::{CLAIM_SWEEP_GROUP, CLAIM_SWEEP_STEP};
    use gobby_core::bootstrap::RouteBackend;

    static TASKS_FAMILY: NamedFamily = NamedFamily("tasks");
    for (mode, backend, hub, bound) in [
        (HUB_BOOTSTRAP, RouteBackend::Native, true, true),
        (HUB_BOOTSTRAP, RouteBackend::Proxy, true, false),
        (HUB_BOOTSTRAP, RouteBackend::Compare, true, false),
        (NODE_BOOTSTRAP, RouteBackend::Native, false, false),
    ] {
        let home = lease_home(mode);
        let families = super::native_families(&[gobby_core::family::lifecycle::ActivationEntry {
            family: &TASKS_FAMILY,
            backend,
        }]);
        let (registry, deps) = super::daemon_lease(
            home.path(),
            NATIVE_STEPS,
            &families,
            None,
            None,
            false,
            None,
        );
        assert_eq!(deps.hub, hub);
        assert_eq!(
            registry
                .bound_natives()
                .iter()
                .any(|name| name == CLAIM_SWEEP_STEP),
            bound
        );
        let spec = registry
            .groups()
            .into_iter()
            .find(|spec| spec.group == CLAIM_SWEEP_GROUP)
            .expect("system automation group");
        assert_eq!(
            spec.native_error_rule(CLAIM_SWEEP_STEP),
            bound.then_some((true, "tick"))
        );
        if !bound {
            assert!(spec.segments.iter().any(|segment| {
                matches!(segment, SegmentSpec::Python { steps } if steps.iter().any(|step| step == CLAIM_SWEEP_STEP))
            }));
        }
    }
}

#[tokio::test]
async fn lease_captures_the_current_config_epoch_per_attempt() {
    use gobby_core::family::ConfigEpoch;

    let home = lease_home(HUB_BOOTSTRAP);
    let family = FamilyContext::unconfigured();
    let (registry, _) = super::daemon_lease(
        home.path(),
        &[],
        &BTreeSet::new(),
        None,
        Some(&family),
        false,
        None,
    );
    let before = registry.capture_attempt().expect("first lease capture");
    let epoch = ConfigEpoch {
        revision: 42,
        active_values: Arc::new(serde_json::Map::from_iter([(
            "synthetic.flag".to_owned(),
            json!(false),
        )])),
    };
    family
        .config_publisher()
        .reload(|| async { Ok::<_, std::convert::Infallible>(epoch.clone()) })
        .await
        .expect("publish the new epoch");
    assert_ne!(before.epoch, epoch);
    assert_eq!(
        registry
            .capture_attempt()
            .expect("next lease capture")
            .epoch,
        epoch
    );
}

#[test]
fn inactive_step_cut_in_a_native_family_stays_python() {
    let registry = cut_worker_row(Some(PROBE_CUT), false);
    assert_eq!(cut_row_state(&registry), python_cut_row());
}

#[test]
fn unknown_step_cut_in_a_native_family_stays_python() {
    let registry = cut_worker_row(Some("probe-unknown-cut"), true);
    assert_eq!(cut_row_state(&registry), python_cut_row());
}

#[test]
fn missing_step_cut_in_a_native_family_stays_python() {
    let registry = cut_worker_row(None, true);
    assert_eq!(cut_row_state(&registry), python_cut_row());
}

#[test]
fn active_step_cut_in_a_native_family_binds() {
    // CONTROL: a known cut with an active owner still admits the native step.
    let registry = cut_worker_row(Some(PROBE_CUT), true);
    assert_eq!(registry.bound_natives(), [STAGED_SINGLE]);
    assert!(registry.statuses().refused_bindings.is_empty());
}

const CHAT_SWEEP_GROUP: &str = "chat-attachment-cleanup";
const CHAT_SWEEP_STEP: &str = "chat-attachment-sweep";

fn chat_sweep_inventory() -> (GroupSpec, &'static NativeEntry) {
    let row = crate::periodic::steps::groups()
        .into_iter()
        .find(|row| row.group == CHAT_SWEEP_GROUP)
        .expect("the existing worker row");
    let entry = NATIVE_STEPS
        .iter()
        .find(|entry| entry.step == CHAT_SWEEP_STEP)
        .expect("the CHAT native registration");
    (row, entry)
}

#[test]
fn chat_sweep_cut_selects_native_only_on_the_admitted_hub() -> anyhow::Result<()> {
    let (row, entry) = chat_sweep_inventory();
    let cut = entry.cut.as_ref().expect("the CHAT cut");
    let unknown_cut = NativeEntry::existing(
        entry.group,
        entry.step,
        entry.family,
        entry.hub_only,
        entry.construct,
    )
    .cut("unadmitted-cut-fixture", cut.active);
    let home = tempfile::tempdir()?;
    let (family, fence, _binding) = chat_sweep_family(home.path())?;
    let context = chat_sweep_context(home.path(), &family, &fence);
    let native_chat = BTreeSet::from(["chat"]);
    for (label, candidate, families, hub, native) in [
        ("admitted hub", entry, &native_chat, true, true),
        ("proxy hub", entry, &BTreeSet::new(), true, false),
        ("native node", entry, &native_chat, false, false),
        ("other cut", &unknown_cut, &native_chat, true, false),
    ] {
        let registry = Registry::new(vec![row.clone()]);
        super::bind_natives(
            &registry,
            std::slice::from_ref(candidate),
            &context,
            families,
            hub,
        );
        let groups = registry.groups();
        if native {
            assert_eq!(registry.advertised_natives(1), [CHAT_SWEEP_STEP], "{label}");
            assert!(
                matches!(
                    groups[0].segments.as_slice(),
                    [SegmentSpec::Native { step, .. }] if step == CHAT_SWEEP_STEP
                ),
                "{label}"
            );
        } else {
            assert!(registry.advertised_natives(1).is_empty(), "{label}");
            assert_eq!(
                groups[0].segments,
                [SegmentSpec::Python {
                    steps: vec![CHAT_SWEEP_STEP.to_owned()]
                }],
                "{label}"
            );
        }
    }
    Ok(())
}

const CHAT_SWEEP_DATABASE_URL: &str = "postgresql://gobby_daemon_runtime@127.0.0.1:9/gobby";

fn chat_sweep_family(
    home: &Path,
) -> anyhow::Result<(
    FamilyContext,
    gobby_core::write_fence::WriteFence,
    crate::native_pools::ActiveLeasePoolBinding,
)> {
    use crate::native_pools::{ActiveLeasePool, build_serve};
    use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, config_channel};
    use gobby_core::write_fence::WriteFence;

    // The temporary family home has no files home, so the sweep never opens this pool.
    let fence = WriteFence::new("chat-sweep-fixture", 1);
    let active = Arc::new(build_serve(CHAT_SWEEP_DATABASE_URL)?.with_fence(fence.clone()));
    let slot = Arc::new(ActiveLeasePool::default());
    let binding = slot.bind(active);
    let mut extensions = Extensions::new();
    extensions.insert_shared(slot);
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let family = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: home.to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    Ok((family, fence, binding))
}

fn chat_sweep_context<'a>(
    home: &'a Path,
    family: &'a FamilyContext,
    fence: &'a gobby_core::write_fence::WriteFence,
) -> NativeContext<'a> {
    NativeContext {
        database_url: CHAT_SWEEP_DATABASE_URL,
        home,
        fence: Some(fence),
        family: Some(family),
        native_families: None,
        clock: None,
    }
}

#[derive(Default)]
struct ChatSweepWorker {
    python_requests: AtomicUsize,
}

impl crate::periodic::WorkerPort for ChatSweepWorker {
    fn request(&self, request: crate::periodic::PeriodicRequest) -> crate::periodic::PortFuture {
        use crate::periodic::{Delivered, PeriodicRequest, PortError};

        let answer = match request {
            PeriodicRequest::Schedule { bound_natives, .. } => {
                assert_eq!(bound_natives, [CHAT_SWEEP_STEP]);
                Ok(Delivered {
                    reply: json!({"groups": [{
                        "group": CHAT_SWEEP_GROUP,
                        "first_run_ms": 0,
                        "segments": [{"segment": 0, "kind": "native", "step": CHAT_SWEEP_STEP}]
                    }]}),
                    dispatched_at: Instant::now(),
                    received_at: Instant::now(),
                })
            }
            PeriodicRequest::Start { .. } | PeriodicRequest::Poll { .. } => {
                self.python_requests.fetch_add(1, Ordering::SeqCst);
                Err(PortError::Closed)
            }
        };
        Box::pin(async move { answer })
    }
}

#[tokio::test(start_paused = true)]
async fn chat_sweep_driver_runs_at_the_captured_delay_and_drains() -> anyhow::Result<()> {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    use gobby_core::family::ConfigEpoch;
    use gobby_core::periodic::AttemptContext;

    let (row, entry) = chat_sweep_inventory();
    assert_eq!(row.cadence.first_run, Duration::ZERO);
    let home = tempfile::tempdir()?;
    let (family, fence, _binding) = chat_sweep_family(home.path())?;
    let epoch = |revision, minutes| ConfigEpoch {
        revision,
        active_values: Arc::new(serde_json::Map::from_iter([(
            "chat.attachment_gc_interval_minutes".to_owned(),
            json!(minutes),
        )])),
    };
    let publisher = family.config_publisher();
    publisher
        .reload(|| async { Ok::<_, anyhow::Error>(epoch(1, 7)) })
        .await?;
    let first_delay = Duration::from_secs(7 * 60);
    let second_delay = Duration::from_secs(19 * 60);
    let began = Arc::new(Mutex::new(Vec::new()));
    let capture = {
        let family = family.clone();
        let began = Arc::clone(&began);
        move || {
            lock(&began).push(Instant::now());
            AttemptContext {
                epoch: family.config_epoch(),
                utc_anchor: std::time::UNIX_EPOCH,
            }
        }
    };
    let registry = Arc::new(Registry::new(vec![row]).with_attempt_capture(capture));
    let context = chat_sweep_context(home.path(), &family, &fence);
    super::bind_natives(
        &registry,
        std::slice::from_ref(entry),
        &context,
        &BTreeSet::from(["chat"]),
        true,
    );
    let native = registry
        .native(CHAT_SWEEP_STEP)
        .expect("the admitted CHAT sweep");
    let (_stop, stop) = watch::channel(false);
    let outcome = native
        .run(
            NativeStop(stop),
            Some(&AttemptContext {
                epoch: family.config_epoch(),
                utc_anchor: std::time::UNIX_EPOCH,
            }),
            None,
        )
        .await;
    assert!(outcome.ok);
    assert_eq!(outcome.next_delay, Some(first_delay));

    let handle = crate::periodic::start(RunnerMode::Rust, Arc::clone(&registry), HUB)
        .expect("start the driver");
    let worker = Arc::new(ChatSweepWorker::default());
    let origin = Instant::now();
    assert!(lock(&began).is_empty());
    handle.attach(crate::periodic::Attachment {
        generation: 1,
        port: worker.clone(),
        succeeded: BTreeSet::new(),
        owner_proof: None,
        held: BTreeMap::new(),
    });
    let tick = Duration::from_secs(1);
    tokio::time::sleep(tick).await;
    assert_eq!(*lock(&began), [origin]);
    let statuses = registry.statuses();
    let row = statuses
        .group(CHAT_SWEEP_GROUP)
        .expect("the CHAT worker row");
    assert!(row.last_result.as_ref().is_some_and(|result| result.ok));
    assert_eq!(row.interval, Some(first_delay));

    publisher
        .reload(|| async { Ok::<_, anyhow::Error>(epoch(2, 19)) })
        .await?;
    tokio::time::sleep(first_delay - 2 * tick).await;
    assert_eq!(
        *lock(&began),
        [origin],
        "the new epoch cannot move a scheduled pass"
    );
    tokio::time::sleep(2 * tick).await;
    let starts = [origin, origin + first_delay];
    assert_eq!(*lock(&began), starts);
    assert_eq!(
        registry
            .statuses()
            .group(CHAT_SWEEP_GROUP)
            .unwrap()
            .interval,
        Some(second_delay)
    );
    handle.drain().await;
    tokio::time::sleep(second_delay).await;
    assert_eq!(
        *lock(&began),
        starts,
        "a drained driver cannot start a new pass"
    );
    assert_eq!(worker.python_requests.load(Ordering::SeqCst), 0);
    Ok(())
}

#[path = "no_worker_tests.rs"]
mod no_worker;
