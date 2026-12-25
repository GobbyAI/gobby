//! The hourly maintenance reindex against a fake store, a fake launch and a fake reindexer,
//! and the `gcode index` child against fake binaries. No hub, no daemon. Pins
//! src/gobby/code_index/maintenance.py:103-245 and eligibility.py:60-86.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use gobby_code::node::hub::job_maintenance::ReconcileOutcome;
use gobby_codeindex::jobs::breaker::{BreakerLimits, BreakerState, Monotonic, SyncCircuitBreaker};
use gobby_codeindex::jobs::maintenance::{
    Eligibility, GcodeCliReindexer, MaintenanceError, MaintenanceJob, MaintenanceLaunch,
    MaintenanceSettings, MaintenanceStore, PassReport, Reindex, Reindexer, resolve_indexed_project,
};
use gobby_codeindex::jobs::maintenance_launch::LaunchLease;
use gobby_codeindex::jobs::sync::{
    FailureKind, IndexedProject, ProjectionFailure, SharedBreaker, StoreError,
};
use gobby_codeindex::jobs::{Interrupted, JobCtx};
use gobby_core::child::ProviderEnvironment;
use gobby_core::installed_set::{native_bin_dir, native_bin_name};
use gobby_core::project::code_index_id_for_root;
use tempfile::TempDir;

type Log = Arc<Mutex<Vec<String>>>;

const P1: &str = "11111111-1111-4111-8111-111111111111";
const P2: &str = "22222222-2222-4222-8222-222222222222";
const P3: &str = "33333333-3333-4333-8333-333333333333";

fn settings() -> MaintenanceSettings {
    MaintenanceSettings {
        interval: Duration::from_secs(3600),
        index_timeout: Duration::from_secs(600),
    }
}

fn ctx() -> JobCtx {
    JobCtx::new(Duration::from_secs(60))
}

/// A checkout whose `.gobby/project.json` names `id`, or none when `id` is `None`.
fn checkout(parent: &Path, name: &str, id: Option<&str>) -> PathBuf {
    let root = parent.join(name);
    fs::create_dir_all(root.join(".gobby")).unwrap();
    if let Some(id) = id {
        fs::write(
            root.join(".gobby").join("project.json"),
            format!(r#"{{"id":"{id}","name":"x"}}"#),
        )
        .unwrap();
    }
    root
}

// --- eligibility (eligibility.py:60-86) ---

#[test]
fn a_registered_project_whose_checkout_names_it_is_active() {
    let dir = TempDir::new().unwrap();
    let root = checkout(dir.path(), "a", Some(P1));

    let decision = resolve_indexed_project(P1, Some(&root), true, false);

    assert_eq!(decision, Eligibility::Active(root));
    assert_eq!(decision.kind(), "active");
}

#[test]
fn a_registered_project_without_a_root_directory_is_missing_root() {
    let dir = TempDir::new().unwrap();
    let absent = dir.path().join("gone");
    let file = dir.path().join("file");
    fs::write(&file, "x").unwrap();

    for root in [None, Some(absent.as_path()), Some(file.as_path())] {
        let decision = resolve_indexed_project(P1, root, true, false);

        assert_eq!(decision, Eligibility::MissingRoot, "{root:?}");
        assert_eq!(decision.kind(), "missing_root");
    }
}

#[test]
fn a_checkout_naming_another_project_or_none_is_an_identity_mismatch() {
    let dir = TempDir::new().unwrap();
    let other = checkout(dir.path(), "other", Some(P2));
    let unnamed = checkout(dir.path(), "unnamed", None);

    for root in [&other, &unnamed] {
        let decision = resolve_indexed_project(P1, Some(root), true, false);

        assert_eq!(decision, Eligibility::IdentityMismatch, "{root:?}");
        assert_eq!(decision.kind(), "identity_mismatch");
    }
}

#[test]
fn a_path_derived_identity_with_a_live_directory_is_an_overlay() {
    let dir = TempDir::new().unwrap();
    let root = checkout(dir.path(), "worktree", None);
    let derived = code_index_id_for_root(&root);

    let decision = resolve_indexed_project(&derived, Some(&root), false, false);

    assert_eq!(decision, Eligibility::Overlay(root));
    assert_eq!(decision.kind(), "overlay");
}

#[test]
fn a_missing_or_deleted_registry_row_is_unregistered_unless_an_overlay() {
    let dir = TempDir::new().unwrap();
    let root = checkout(dir.path(), "worktree", None);
    let derived = code_index_id_for_root(&root);
    let named = checkout(dir.path(), "named", Some(P1));

    let cases: [(&str, Option<&Path>, bool, bool); 5] = [
        // A deleted row never counts as an overlay, whatever its root.
        (&derived, Some(&root), true, true),
        (&derived, Some(&root), false, true),
        // An id that is not the root's derived id.
        (P1, Some(&root), false, false),
        (P1, Some(&named), true, true),
        (&derived, None, false, false),
    ];
    for (id, root, exists, deleted) in cases {
        let decision = resolve_indexed_project(id, root, exists, deleted);

        assert_eq!(decision, Eligibility::Unregistered, "{id} {root:?}");
        assert_eq!(decision.kind(), "unregistered");
    }
}

#[test]
fn the_first_pass_waits_a_whole_interval() {
    assert_eq!(settings().first_delay(), Duration::from_secs(3600));
}

// --- the pass, with fakes ---

#[derive(Default)]
struct FakeStore {
    log: Log,
    projects: Mutex<Vec<IndexedProject>>,
    /// `(exists, deleted)`; absent ids read as `(false, false)`.
    registry: Mutex<HashMap<String, (bool, bool)>>,
    failed_clears: Mutex<Vec<String>>,
    /// Event prefixes that fail.
    failing: Mutex<Vec<String>>,
}

impl FakeStore {
    fn record(&self, event: String) -> Result<(), StoreError> {
        let failing = self
            .failing
            .lock()
            .unwrap()
            .iter()
            .any(|prefix| event.starts_with(prefix.as_str()));
        self.log.lock().unwrap().push(event.clone());
        if failing {
            Err(StoreError::Other(format!("{event} failed")))
        } else {
            Ok(())
        }
    }
}

impl MaintenanceStore for FakeStore {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError> {
        self.record("list_projects".into())?;
        Ok(self.projects.lock().unwrap().clone())
    }

    fn registry_state(&self, project_id: &str) -> Result<(bool, bool), StoreError> {
        self.record(format!("registry_state {project_id}"))?;
        Ok(self
            .registry
            .lock()
            .unwrap()
            .get(project_id)
            .copied()
            .unwrap_or((false, false)))
    }

    fn reconcile_stale_selector(
        &self,
        project_id: &str,
        reason: &str,
    ) -> Result<ReconcileOutcome, StoreError> {
        self.record(format!("reconcile {project_id} {reason}"))?;
        if self
            .failed_clears
            .lock()
            .unwrap()
            .iter()
            .any(|id| id == project_id)
        {
            Ok(ReconcileOutcome::Failed)
        } else {
            Ok(ReconcileOutcome::Reconciled)
        }
    }

    fn purge_missing_project(&self, project_id: &str) -> Result<(), StoreError> {
        self.record(format!("purge {project_id}"))
    }
}

struct FakeLaunch {
    log: Log,
    refuse: Mutex<Vec<String>>,
}

impl MaintenanceLaunch for FakeLaunch {
    fn open(&self, project_id: &str, timeout: Duration) -> Result<LaunchLease, String> {
        self.log
            .lock()
            .unwrap()
            .push(format!("launch {project_id} {}s", timeout.as_secs()));
        if self
            .refuse
            .lock()
            .unwrap()
            .iter()
            .any(|id| id == project_id)
        {
            return Err("grant refused".into());
        }
        Ok(
            ProviderEnvironment::from([(OsString::from("GRANT"), OsString::from(project_id))])
                .into(),
        )
    }
}

struct FakeReindexer {
    log: Log,
    results: Mutex<HashMap<PathBuf, Reindex>>,
}

impl Reindexer for FakeReindexer {
    fn reindex(&self, root: &Path, env: &ProviderEnvironment, timeout: Duration) -> Reindex {
        let grant = env
            .get(&OsString::from("GRANT"))
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = root.file_name().unwrap().to_string_lossy().into_owned();
        self.log.lock().unwrap().push(format!(
            "reindex {name} grant={grant} {}s",
            timeout.as_secs()
        ));
        self.results
            .lock()
            .unwrap()
            .get(root)
            .cloned()
            .unwrap_or(Reindex::Indexed)
    }
}

#[derive(Clone, Default)]
struct Clock(Arc<AtomicU64>);

impl Clock {
    fn monotonic(&self) -> Monotonic {
        let millis = Arc::clone(&self.0);
        Arc::new(move || Duration::from_millis(millis.load(Ordering::SeqCst)))
    }

    fn advance(&self, by: Duration) {
        self.0.fetch_add(by.as_millis() as u64, Ordering::SeqCst);
    }
}

struct Harness {
    dir: TempDir,
    log: Log,
    store: Arc<FakeStore>,
    launch: Arc<FakeLaunch>,
    reindexer: Arc<FakeReindexer>,
    clock: Clock,
    breaker: SharedBreaker,
}

impl Harness {
    fn new() -> Self {
        let log = Log::default();
        let clock = Clock::default();
        Self {
            dir: TempDir::new().unwrap(),
            store: Arc::new(FakeStore {
                log: Arc::clone(&log),
                ..FakeStore::default()
            }),
            launch: Arc::new(FakeLaunch {
                log: Arc::clone(&log),
                refuse: Mutex::default(),
            }),
            reindexer: Arc::new(FakeReindexer {
                log: Arc::clone(&log),
                results: Mutex::default(),
            }),
            // One failure opens the breaker for 30s on the harness clock.
            breaker: Arc::new(Mutex::new(SyncCircuitBreaker::with_clock(
                "daemon-config",
                "daemon",
                "maintenance reindex",
                BreakerLimits {
                    failure_threshold: 1,
                    base_backoff: Duration::from_secs(30),
                    max_backoff: Duration::from_secs(900),
                },
                clock.monotonic(),
            ))),
            clock,
            log,
        }
    }

    /// A registered, active project `id` with its checkout at `<tmp>/<name>`.
    fn active(&self, id: &str, name: &str) -> PathBuf {
        let root = checkout(self.dir.path(), name, Some(id));
        self.add(id, Some(root.clone()), (true, false));
        root
    }

    fn add(&self, id: &str, root: Option<PathBuf>, registry: (bool, bool)) {
        self.store.projects.lock().unwrap().push(IndexedProject {
            id: id.into(),
            root,
        });
        self.store
            .registry
            .lock()
            .unwrap()
            .insert(id.into(), registry);
    }

    fn result(&self, root: &Path, result: Reindex) {
        self.reindexer
            .results
            .lock()
            .unwrap()
            .insert(root.to_path_buf(), result);
    }

    /// Open the breaker and let its backoff elapse: the next attempt is a half-open probe,
    /// which a success closes, a failure reopens, and an inconclusive result releases open.
    fn half_open(&self) {
        self.breaker.lock().unwrap().record_failure();
        assert_eq!(self.breaker_state(), BreakerState::Open);
        self.clock.advance(Duration::from_secs(31));
    }

    fn job(&self) -> MaintenanceJob {
        MaintenanceJob::new(
            Arc::clone(&self.store) as Arc<dyn MaintenanceStore>,
            Some(Arc::clone(&self.launch) as Arc<dyn MaintenanceLaunch>),
            Some(Arc::clone(&self.reindexer) as Arc<dyn Reindexer>),
            Arc::clone(&self.breaker),
        )
    }

    fn pass(&self) -> PassReport {
        self.job().pass(&ctx(), &settings()).expect("pass")
    }

    fn events(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn breaker_state(&self) -> BreakerState {
        self.breaker.lock().unwrap().state()
    }
}

fn failed(kind: FailureKind) -> Reindex {
    Reindex::Failed(ProjectionFailure::new(kind, "detail"))
}

#[test]
fn an_active_project_is_reindexed_under_its_launch_with_the_index_timeout() {
    let h = Harness::new();
    h.active(P1, "a");

    let report = h.pass();

    assert_eq!(
        report,
        PassReport {
            reindexed: vec![P1.into()],
            ..PassReport::default()
        }
    );
    assert_eq!(
        h.events(),
        [
            "list_projects".to_string(),
            format!("registry_state {P1}"),
            format!("launch {P1} 600s"),
            format!("reindex a grant={P1} 600s"),
        ]
    );
}

#[test]
fn a_reindex_success_closes_a_half_open_breaker() {
    let h = Harness::new();
    h.active(P1, "a");
    h.half_open();

    let report = h.pass();

    assert_eq!(report.reindexed, [P1]);
    assert_eq!(h.breaker_state(), BreakerState::Closed);
}

#[test]
fn a_live_overlay_is_left_to_its_own_trigger() {
    let h = Harness::new();
    let root = checkout(h.dir.path(), "worktree", None);
    let derived = code_index_id_for_root(&root);
    h.add(&derived, Some(root), (false, false));

    let report = h.pass();

    assert_eq!(
        report,
        PassReport {
            overlays: vec![derived.clone()],
            ..PassReport::default()
        }
    );
    assert_eq!(
        h.events(),
        [
            "list_projects".to_string(),
            format!("registry_state {derived}")
        ]
    );
}

#[test]
fn each_stale_selector_is_reconciled_with_its_kind_as_the_reason() {
    let h = Harness::new();
    h.add(P1, Some(h.dir.path().join("absent")), (true, false));
    let other = checkout(h.dir.path(), "other", Some(P2));
    h.add(P3, Some(other), (true, false));
    h.add(P2, None, (false, false));
    h.store.failed_clears.lock().unwrap().push(P2.into());

    let report = h.pass();

    assert_eq!(
        report,
        PassReport {
            reconciled: vec![
                (P1.into(), "missing_root", ReconcileOutcome::Reconciled),
                (P3.into(), "identity_mismatch", ReconcileOutcome::Reconciled),
                (P2.into(), "unregistered", ReconcileOutcome::Failed),
            ],
            ..PassReport::default()
        }
    );
    assert!(
        !h.events().iter().any(|event| event.starts_with("launch")),
        "{:?}",
        h.events()
    );
}

#[test]
fn an_open_breaker_keeps_an_active_project_from_a_reindex() {
    let h = Harness::new();
    h.active(P1, "a");
    h.breaker.lock().unwrap().record_failure();

    let report = h.pass();

    assert_eq!(
        report,
        PassReport {
            not_attempted: vec![P1.into()],
            ..PassReport::default()
        }
    );
    assert!(
        !h.events().iter().any(|event| event.starts_with("launch")),
        "{:?}",
        h.events()
    );
    assert_eq!(h.breaker_state(), BreakerState::Open);
}

#[test]
fn a_missing_launch_or_reindexer_keeps_every_active_project_from_a_reindex() {
    let h = Harness::new();
    h.active(P1, "a");
    let jobs = [
        MaintenanceJob::new(
            Arc::clone(&h.store) as Arc<dyn MaintenanceStore>,
            None,
            Some(Arc::clone(&h.reindexer) as Arc<dyn Reindexer>),
            Arc::clone(&h.breaker),
        ),
        MaintenanceJob::new(
            Arc::clone(&h.store) as Arc<dyn MaintenanceStore>,
            Some(Arc::clone(&h.launch) as Arc<dyn MaintenanceLaunch>),
            None,
            Arc::clone(&h.breaker),
        ),
    ];

    for job in jobs {
        let report = job.pass(&ctx(), &settings()).expect("pass");

        assert_eq!(report.not_attempted, [P1]);
        assert!(report.reindexed.is_empty() && report.failed.is_empty());
    }
    assert!(
        !h.events()
            .iter()
            .any(|event| event.starts_with("launch") || event.starts_with("reindex")),
        "{:?}",
        h.events()
    );
}

#[test]
fn a_refused_launch_is_inconclusive_and_the_pass_goes_on() {
    let h = Harness::new();
    h.active(P1, "a");
    h.active(P2, "b");
    h.launch.refuse.lock().unwrap().push(P1.into());
    h.half_open();

    let report = h.pass();

    assert_eq!(report.failed, [P1]);
    assert_eq!(
        report.not_attempted,
        [P2],
        "the released probe leaves the breaker open for the next project"
    );
    assert_eq!(h.breaker_state(), BreakerState::Open);
    assert!(
        !h.events().iter().any(|event| event.starts_with("reindex")),
        "{:?}",
        h.events()
    );
}

#[test]
fn a_refused_launch_under_a_closed_breaker_leaves_the_next_project_to_run() {
    let h = Harness::new();
    h.active(P1, "a");
    h.active(P2, "b");
    h.launch.refuse.lock().unwrap().push(P1.into());

    let report = h.pass();

    assert_eq!(report.failed, [P1]);
    assert_eq!(report.reindexed, [P2]);
    assert_eq!(h.breaker_state(), BreakerState::Closed);
}

#[test]
fn a_busy_index_lock_is_a_breaker_success_and_a_skip() {
    let h = Harness::new();
    let root = h.active(P1, "a");
    h.result(&root, Reindex::Busy);
    h.half_open();

    let report = h.pass();

    assert_eq!(
        report,
        PassReport {
            busy: vec![P1.into()],
            ..PassReport::default()
        }
    );
    assert_eq!(h.breaker_state(), BreakerState::Closed);
}

#[test]
fn unreachable_daemon_config_is_a_breaker_failure() {
    let h = Harness::new();
    let root = h.active(P1, "a");
    h.result(&root, failed(FailureKind::ConfigUnavailable));

    let report = h.pass();

    assert_eq!(report.failed, [P1]);
    assert_eq!(h.breaker_state(), BreakerState::Open);
}

#[test]
fn a_child_that_could_not_run_is_inconclusive_for_the_breaker() {
    let h = Harness::new();
    let root = h.active(P1, "a");
    h.result(&root, failed(FailureKind::Unavailable));
    h.half_open();

    let report = h.pass();

    assert_eq!(report.failed, [P1]);
    assert_eq!(h.breaker_state(), BreakerState::Open);

    // Closed, an inconclusive result neither counts as a failure nor opens it.
    let h = Harness::new();
    let root = h.active(P1, "a");
    h.result(&root, failed(FailureKind::Unavailable));

    assert_eq!(h.pass().failed, [P1]);
    assert_eq!(h.breaker_state(), BreakerState::Closed);
}

#[test]
fn a_timed_out_or_otherwise_failed_reindex_is_a_breaker_success_and_a_project_failure() {
    for kind in [
        FailureKind::Timeout,
        FailureKind::Command,
        FailureKind::EmbeddingTransport,
    ] {
        let h = Harness::new();
        let root = h.active(P1, "a");
        h.result(&root, failed(kind.clone()));
        h.half_open();

        let report = h.pass();

        assert_eq!(
            report,
            PassReport {
                failed: vec![P1.into()],
                ..PassReport::default()
            },
            "{kind:?}"
        );
        assert_eq!(h.breaker_state(), BreakerState::Closed, "{kind:?}");
    }
}

#[test]
fn a_project_gcode_no_longer_knows_is_purged() {
    let h = Harness::new();
    let root = h.active(P1, "a");
    h.result(&root, failed(FailureKind::ProjectNotFound));
    h.half_open();

    let report = h.pass();

    assert_eq!(
        report,
        PassReport {
            purged: vec![P1.into()],
            ..PassReport::default()
        }
    );
    assert_eq!(h.events().last().unwrap(), &format!("purge {P1}"));
    assert_eq!(h.breaker_state(), BreakerState::Closed);
}

#[test]
fn a_store_error_stops_the_pass() {
    for failing in ["list_projects", "registry_state", "reconcile", "purge"] {
        let h = Harness::new();
        h.add(P2, None, (false, false));
        let root = h.active(P1, "a");
        h.result(&root, failed(FailureKind::ProjectNotFound));
        h.store.failing.lock().unwrap().push(failing.into());

        let outcome = h.job().pass(&ctx(), &settings());

        assert!(
            matches!(outcome, Err(MaintenanceError::Store(StoreError::Other(_)))),
            "{failing}: {outcome:?}"
        );
    }
}

#[test]
fn a_pass_stops_at_a_cancelled_context() {
    let h = Harness::new();
    h.active(P1, "a");
    let ctx = ctx();
    ctx.cancel();

    let outcome = h.job().pass(&ctx, &settings());

    assert!(
        matches!(
            outcome,
            Err(MaintenanceError::Interrupted(Interrupted::Stopped))
        ),
        "{outcome:?}"
    );
    assert!(
        !h.events().iter().any(|event| event.starts_with("reindex")),
        "{:?}",
        h.events()
    );
}

// --- the driver step ---

#[test]
fn step_runs_a_pass_and_asks_for_the_interval() {
    let h = Harness::new();
    h.active(P1, "a");

    let ran = h.job().step(&ctx(), &settings());

    assert!(ran.ok);
    assert_eq!(ran.error, None);
    assert_eq!(ran.next_delay, Some(Duration::from_secs(3600)));
    assert!(
        h.events()
            .iter()
            .any(|event| event.starts_with("reindex a")),
        "{:?}",
        h.events()
    );
}

#[test]
fn step_reports_a_failed_pass_and_still_waits_the_interval() {
    let h = Harness::new();
    h.store.failing.lock().unwrap().push("list_projects".into());

    let failed = h.job().step(&ctx(), &settings());

    assert!(!failed.ok);
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("list_projects failed")),
        "{:?}",
        failed.error
    );
    assert_eq!(failed.next_delay, Some(Duration::from_secs(3600)));
}

// --- the `gcode index` child (gcode_gateway.py:429-444) ---

// These fixtures execute a chmod'd POSIX shell script as gcode.
#[cfg(unix)]
fn fake_gcode(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("gcode");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake gcode");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod fake gcode");
    path
}

#[cfg(unix)]
fn reindex(body: &str, timeout: Duration) -> Reindex {
    let dir = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    GcodeCliReindexer::new(fake_gcode(dir.path(), body)).reindex(
        root.path(),
        &ProviderEnvironment::new(),
        timeout,
    )
}

fn failure_kind(outcome: &Reindex) -> FailureKind {
    match outcome {
        Reindex::Failed(failure) => failure.kind.clone(),
        other => panic!("expected a failure, got {other:?}"),
    }
}

#[test]
fn installed_reindexer_runs_the_managed_gcode() {
    let reindexer = GcodeCliReindexer::installed().expect("a home");

    assert_eq!(
        reindexer.binary(),
        native_bin_dir()
            .expect("a home")
            .join(native_bin_name("gcode"))
    );
}

#[cfg(unix)]
#[test]
fn reindex_runs_python_argv_with_the_launch_environment() {
    let dir = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let body = r#"printf '%s\n' "$@" > "$MAINT_RECORD"
printf 'marker=%s\n' "$MAINT_MARKER" >> "$MAINT_RECORD""#;
    let env = ProviderEnvironment::from([
        (
            OsString::from("MAINT_RECORD"),
            dir.path().join("record").into_os_string(),
        ),
        (OsString::from("MAINT_MARKER"), OsString::from("granted")),
    ]);
    let reindexer = GcodeCliReindexer::new(fake_gcode(dir.path(), body));

    let outcome = reindexer.reindex(root.path(), &env, Duration::from_secs(10));

    assert_eq!(outcome, Reindex::Indexed);
    let recorded = fs::read_to_string(dir.path().join("record")).unwrap();
    let root = root.path().to_string_lossy().into_owned();
    assert_eq!(
        recorded.lines().collect::<Vec<_>>(),
        [
            "index",
            "--project",
            root.as_str(),
            "--skip-if-locked",
            "marker=granted",
        ]
    );
}

#[cfg(unix)]
#[test]
fn exit_three_is_a_busy_index_lock() {
    let outcome = reindex(
        "echo 'index lock held' >&2\nexit 3",
        Duration::from_secs(10),
    );

    assert_eq!(outcome, Reindex::Busy);
}

/// Python raises the config error from the command's stderr before it reads exit 3.
#[cfg(unix)]
#[test]
fn unreachable_daemon_config_wins_over_any_exit_status() {
    for exit in [1, 3] {
        let body = format!(
            "echo 'Error: daemon effective config request failed: daemon could not be reached' >&2\nexit {exit}"
        );

        let outcome = reindex(&body, Duration::from_secs(10));

        assert_eq!(
            failure_kind(&outcome),
            FailureKind::ConfigUnavailable,
            "exit {exit}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_project_gcode_does_not_know_is_project_not_found() {
    let outcome = reindex(
        "echo \"Error: Project 'p1' not found\" >&2\nexit 1",
        Duration::from_secs(10),
    );

    assert_eq!(failure_kind(&outcome), FailureKind::ProjectNotFound);
}

#[cfg(unix)]
#[test]
fn any_other_failed_exit_is_a_command_failure_without_its_credentials() {
    let outcome = reindex(
        "echo 'Error: connect postgresql://gobby:hunter2@127.0.0.1:1/gobby failed' >&2\nexit 1",
        Duration::from_secs(10),
    );

    let Reindex::Failed(failure) = outcome else {
        panic!("expected a failure, got {outcome:?}");
    };
    assert_eq!(failure.kind, FailureKind::Command);
    assert!(
        failure.detail.starts_with("gcode exited 1: "),
        "{}",
        failure.detail
    );
    assert!(!failure.detail.contains("hunter2"), "{}", failure.detail);
}

#[cfg(unix)]
#[test]
fn a_reindex_past_its_timeout_is_stopped_as_a_timeout() {
    let started = Instant::now();

    let outcome = reindex("sleep 30 &\nwait", Duration::from_millis(300));

    assert_eq!(failure_kind(&outcome), FailureKind::Timeout);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_missing_binary_is_unavailable() {
    let dir = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let reindexer = GcodeCliReindexer::new(dir.path().join("absent-gcode"));

    let outcome = reindexer.reindex(
        root.path(),
        &ProviderEnvironment::new(),
        Duration::from_secs(10),
    );

    assert_eq!(failure_kind(&outcome), FailureKind::Unavailable);
}

#[test]
fn maintenance_dispatches_enrichment_after_active_project_reindex() {
    let h = Harness::new();
    let root = h.active(P1, "a");
    h.add(P2, None, (true, false));
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    let reindex_log = Arc::clone(&h.log);
    let job = h.job().with_enrichment(move |_, project_id, project_root| {
        assert!(
            reindex_log
                .lock()
                .unwrap()
                .iter()
                .any(|event| { event == &format!("reindex a grant={P1} 600s") })
        );
        captured
            .lock()
            .unwrap()
            .push((project_id.to_owned(), project_root.to_owned()));
    });

    let report = job.pass(&ctx(), &settings()).expect("maintenance pass");

    assert_eq!(report.reindexed, [P1]);
    assert_eq!(*events.lock().unwrap(), [(P1.to_owned(), root)]);
}

#[test]
fn enrichment_skips_purged_projects_and_runs_after_other_reindex_failures() {
    let h = Harness::new();
    let purged = h.active(P1, "a");
    let timed_out = h.active(P2, "b");
    h.result(&purged, failed(FailureKind::ProjectNotFound));
    h.result(&timed_out, failed(FailureKind::Timeout));
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    let job = h.job().with_enrichment(move |_, project, _| {
        captured.lock().unwrap().push(project.to_owned());
    });

    let report = job.pass(&ctx(), &settings()).unwrap();

    assert_eq!(report.purged, [P1]);
    assert_eq!(report.failed, [P2]);
    assert_eq!(*events.lock().unwrap(), [P2]);
}
