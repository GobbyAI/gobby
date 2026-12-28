//! The launch lease's revocation order (#26937). Every maintenance child runs under a lease
//! that the caller releases explicitly once the child has exited, on every outcome: a normal
//! exit, a non-zero exit, a spawn failure and a timeout kill, for the reindex, the orphan
//! clears and the graph listing. A refused launch runs no child at all. `Drop` is only a
//! backstop: it revokes once for a caller that unwinds, and never a second time after an
//! explicit release. A run whose future the driver drops still revokes after its child.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_code::node::hub::job_maintenance::ReconcileOutcome;
use gobby_codeindex::jobs::breaker::{BreakerLimits, SyncCircuitBreaker};
use gobby_codeindex::jobs::maintenance::{
    MAINTENANCE, MaintenanceJob, MaintenanceLaunch, MaintenanceSettings, MaintenanceStore, Reindex,
    Reindexer,
};
use gobby_codeindex::jobs::maintenance_launch::LaunchLease;
use gobby_codeindex::jobs::maintenance_sweep::{
    ClearOutcome, ListTarget, MaintenanceSweep, ProjectionStores, PurgeCounts, SweepCommands,
    SweepStore,
};
use gobby_codeindex::jobs::sync::{
    FailureKind, IndexedProject, ProjectionFailure, SharedBreaker, StoreError,
};
use gobby_codeindex::jobs::{JobCtx, JobOutcome, JobSlot, run_blocking};
use gobby_core::child::ProviderEnvironment;
use gobby_core::periodic::NativeStop;
use tempfile::TempDir;
use tokio::sync::watch;

const ACTIVE: &str = "a7c1e0d2-4b3f-4e5a-9c8d-1f2e3d4c5b6a";
const ORPHAN: &str = "b8d2f1e3-5c4a-4f6b-8d9e-2a3f4e5d6c7b";
const TARGET: &str = "c9e3a2f4-6d5b-4a7c-9e8f-3b4a5f6e7d8c";
/// Grant material a lease carries; no log, error or `Debug` may show it.
const SECRET: &str = "postgresql://gobby_mnt_x:launch-secret@hub/gobby";

type Log = Arc<Mutex<Vec<String>>>;

fn push(log: &Log, event: impl Into<String>) {
    log.lock().unwrap().push(event.into());
}

fn events(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

fn settings() -> MaintenanceSettings {
    MaintenanceSettings {
        interval: Duration::from_secs(3600),
        index_timeout: Duration::from_secs(600),
    }
}

fn breaker() -> SharedBreaker {
    Arc::new(Mutex::new(SyncCircuitBreaker::new(
        "daemon-config",
        "daemon",
        "maintenance reindex",
        BreakerLimits {
            failure_threshold: 5,
            base_backoff: Duration::from_secs(30),
            max_backoff: Duration::from_secs(900),
        },
    )))
}

fn failure(kind: FailureKind, detail: &str) -> Reindex {
    Reindex::Failed(ProjectionFailure {
        kind,
        transient_text: false,
        detail: detail.into(),
    })
}

/// A launch whose leases record their release.
struct RecordingLaunch {
    log: Log,
    refuse: bool,
}

impl MaintenanceLaunch for RecordingLaunch {
    fn open(&self, project_id: &str, _timeout: Duration) -> Result<LaunchLease, String> {
        push(&self.log, format!("open {project_id}"));
        if self.refuse {
            return Err("grant refused".into());
        }
        let log = Arc::clone(&self.log);
        let id = project_id.to_owned();
        Ok(LaunchLease::with_release(
            ProviderEnvironment::from([(OsString::from("GRANT"), OsString::from(SECRET))]),
            Box::new(move || {
                push(&log, format!("release {id}"));
                Ok(())
            }),
        ))
    }
}

/// One registered project with its checkout, and the hub-wide orphans and listing targets.
#[derive(Default)]
struct Store {
    log: Log,
    projects: Vec<IndexedProject>,
}

impl MaintenanceStore for Store {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError> {
        Ok(self.projects.clone())
    }

    fn registry_state(&self, _project_id: &str) -> Result<(bool, bool), StoreError> {
        Ok((true, false))
    }

    fn reconcile_stale_selector(
        &self,
        _project_id: &str,
        _reason: &str,
    ) -> Result<ReconcileOutcome, StoreError> {
        Ok(ReconcileOutcome::Reconciled)
    }

    fn purge_missing_project(&self, project_id: &str) -> Result<(), StoreError> {
        push(&self.log, format!("purge {project_id}"));
        Ok(())
    }
}

struct Sweeps {
    log: Log,
    orphans: Mutex<Vec<String>>,
    targets: Vec<String>,
}

impl SweepStore for Sweeps {
    fn orphans(&self) -> Result<Vec<String>, StoreError> {
        Ok(std::mem::take(&mut *self.orphans.lock().unwrap()))
    }

    fn purge_orphan(&self, project_id: &str) -> Result<Option<PurgeCounts>, StoreError> {
        push(&self.log, format!("purge-orphan {project_id}"));
        Ok(Some(PurgeCounts::default()))
    }

    fn graph_listing_targets(&self, _active: &[String]) -> Result<Vec<String>, StoreError> {
        Ok(self.targets.clone())
    }

    fn adopt_graph_projects(&self, _ids: &[String]) -> Result<Vec<String>, StoreError> {
        Ok(Vec::new())
    }
}

/// `gcode` children that record themselves; a clear may fail.
struct Commands {
    log: Log,
    clear: ClearOutcome,
}

impl SweepCommands for Commands {
    fn graph_clear_orphan(
        &self,
        project_id: &str,
        _env: &ProviderEnvironment,
        _cutoff: std::time::SystemTime,
        _cleanup_cutoff: std::time::SystemTime,
    ) -> ClearOutcome {
        push(&self.log, format!("graph-clear {project_id}"));
        self.clear.clone()
    }

    fn vector_clear_orphan(&self, project_id: &str, _env: &ProviderEnvironment) -> ClearOutcome {
        push(&self.log, format!("vector-clear {project_id}"));
        self.clear.clone()
    }

    fn graph_projects(
        &self,
        target: ListTarget<'_>,
        _env: &ProviderEnvironment,
    ) -> Result<Vec<String>, ProjectionFailure> {
        let ListTarget::ProjectId(id) = target else {
            push(&self.log, "list root");
            return Ok(Vec::new());
        };
        push(&self.log, format!("list {id}"));
        Ok(Vec::new())
    }
}

/// A reindex child that records itself and ends as told.
struct Child {
    log: Log,
    result: Reindex,
}

impl Reindexer for Child {
    fn reindex(&self, root: &Path, _env: &ProviderEnvironment, _timeout: Duration) -> Reindex {
        let name = root.file_name().unwrap().to_string_lossy().into_owned();
        push(&self.log, format!("child {name}"));
        self.result.clone()
    }
}

/// A checkout whose `.gobby/project.json` names `id`.
fn checkout(parent: &Path, id: &str) -> PathBuf {
    let root = parent.join(id);
    fs::create_dir_all(root.join(".gobby")).unwrap();
    fs::write(
        root.join(".gobby").join("project.json"),
        format!(r#"{{"id":"{id}","name":"x"}}"#),
    )
    .unwrap();
    root
}

fn active_job(dir: &TempDir, log: &Log, reindexer: Arc<dyn Reindexer>) -> MaintenanceJob {
    let store = Store {
        log: Arc::clone(log),
        projects: vec![IndexedProject {
            id: ACTIVE.into(),
            root: Some(checkout(dir.path(), ACTIVE)),
        }],
    };
    MaintenanceJob::new(
        Arc::new(store),
        Some(Arc::new(RecordingLaunch {
            log: Arc::clone(log),
            refuse: false,
        })),
        Some(reindexer),
        breaker(),
    )
}

/// A job with no active project whose sweep sees `orphans` and lists `targets`.
fn sweep_job(log: &Log, orphans: &[&str], targets: &[&str], clear: ClearOutcome) -> MaintenanceJob {
    let sweep = MaintenanceSweep::new(
        Arc::new(Sweeps {
            log: Arc::clone(log),
            orphans: Mutex::new(orphans.iter().map(|id| (*id).to_owned()).collect()),
            targets: targets.iter().map(|id| (*id).to_owned()).collect(),
        }),
        Some(Arc::new(Commands {
            log: Arc::clone(log),
            clear,
        })),
        Arc::new(|| ProjectionStores {
            graph: true,
            embedding: true,
        }),
        None,
    );
    MaintenanceJob::new(
        Arc::new(Store::default()),
        Some(Arc::new(RecordingLaunch {
            log: Arc::clone(log),
            refuse: false,
        })),
        Some(Arc::new(Child {
            log: Arc::clone(log),
            result: Reindex::Indexed,
        })),
        breaker(),
    )
    .with_sweep(sweep)
}

#[test]
fn reindex_revokes_after_its_child_on_every_exit() {
    let cases = [
        ("normal exit", Reindex::Indexed),
        (
            "non-zero exit",
            failure(FailureKind::Command, "exit status 2"),
        ),
        (
            "spawn failure",
            failure(FailureKind::Unavailable, "could not start gcode"),
        ),
        (
            "timeout kill",
            failure(FailureKind::Timeout, "killed after 600s"),
        ),
    ];
    for (case, result) in cases {
        let dir = TempDir::new().unwrap();
        let log = Log::default();
        let child = Arc::new(Child {
            log: Arc::clone(&log),
            result,
        });
        active_job(&dir, &log, child)
            .pass(&JobCtx::new(Duration::from_secs(60)), &settings())
            .expect("pass");
        assert_eq!(
            events(&log),
            [
                format!("open {ACTIVE}"),
                format!("child {ACTIVE}"),
                format!("release {ACTIVE}"),
            ],
            "{case}: the grant is revoked once, after the child"
        );
    }
}

#[test]
fn a_missing_project_is_revoked_before_its_purge() {
    let dir = TempDir::new().unwrap();
    let log = Log::default();
    let child = Arc::new(Child {
        log: Arc::clone(&log),
        result: failure(FailureKind::ProjectNotFound, "no such project"),
    });
    active_job(&dir, &log, child)
        .pass(&JobCtx::new(Duration::from_secs(60)), &settings())
        .expect("pass");
    assert_eq!(
        events(&log),
        [
            format!("open {ACTIVE}"),
            format!("child {ACTIVE}"),
            format!("release {ACTIVE}"),
            format!("purge {ACTIVE}"),
        ]
    );
}

#[test]
fn orphan_clears_revoke_after_both_children() {
    let log = Log::default();
    sweep_job(&log, &[ORPHAN], &[], ClearOutcome::Cleared)
        .pass(&JobCtx::new(Duration::from_secs(60)), &settings())
        .expect("pass");
    assert_eq!(
        events(&log),
        [
            format!("open {ORPHAN}"),
            format!("graph-clear {ORPHAN}"),
            format!("vector-clear {ORPHAN}"),
            format!("release {ORPHAN}"),
            format!("purge-orphan {ORPHAN}"),
        ],
        "the grant goes before the hub row"
    );
}

#[test]
fn a_failed_orphan_clear_still_revokes() {
    let log = Log::default();
    let failed = ClearOutcome::Failed(ProjectionFailure {
        kind: FailureKind::Command,
        transient_text: false,
        detail: "exit status 1".into(),
    });
    sweep_job(&log, &[ORPHAN], &[], failed)
        .pass(&JobCtx::new(Duration::from_secs(60)), &settings())
        .expect("pass");
    assert_eq!(
        events(&log),
        [
            format!("open {ORPHAN}"),
            format!("graph-clear {ORPHAN}"),
            format!("release {ORPHAN}"),
        ],
        "a failed clear keeps the orphan and still revokes its grant"
    );
}

#[test]
fn a_graph_listing_revokes_after_its_child() {
    let log = Log::default();
    sweep_job(&log, &[], &[TARGET], ClearOutcome::Cleared)
        .pass(&JobCtx::new(Duration::from_secs(60)), &settings())
        .expect("pass");
    assert_eq!(
        events(&log),
        [
            format!("open {TARGET}"),
            format!("list {TARGET}"),
            format!("release {TARGET}"),
        ]
    );
}

#[test]
fn a_refused_launch_runs_no_child_and_fails_the_project() {
    let dir = TempDir::new().unwrap();
    let log = Log::default();
    let store = Store {
        log: Arc::clone(&log),
        projects: vec![IndexedProject {
            id: ACTIVE.into(),
            root: Some(checkout(dir.path(), ACTIVE)),
        }],
    };
    let job = MaintenanceJob::new(
        Arc::new(store),
        Some(Arc::new(RecordingLaunch {
            log: Arc::clone(&log),
            refuse: true,
        })),
        Some(Arc::new(Child {
            log: Arc::clone(&log),
            result: Reindex::Indexed,
        })),
        breaker(),
    );
    let report = job
        .pass(&JobCtx::new(Duration::from_secs(60)), &settings())
        .expect("pass");
    assert_eq!(
        events(&log),
        [format!("open {ACTIVE}")],
        "no child, no ambient run"
    );
    assert_eq!(report.failed, [ACTIVE.to_owned()]);
    assert!(report.reindexed.is_empty());
}

fn counted_lease(count: &Arc<AtomicUsize>) -> LaunchLease {
    let count = Arc::clone(count);
    LaunchLease::with_release(
        ProviderEnvironment::from([(OsString::from("GRANT"), OsString::from(SECRET))]),
        Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }),
    )
}

#[test]
fn an_explicit_release_revokes_once_and_drop_adds_none() {
    let count = Arc::new(AtomicUsize::new(0));
    counted_lease(&count).release().expect("release");
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "explicit release revokes once"
    );
}

#[test]
fn drop_revokes_an_unreleased_lease_once() {
    let count = Arc::new(AtomicUsize::new(0));
    drop(counted_lease(&count));
    assert_eq!(count.load(Ordering::SeqCst), 1, "drop is the backstop");
}

#[test]
fn a_release_failure_is_reported_without_grant_material() {
    let lease = LaunchLease::with_release(
        ProviderEnvironment::from([(OsString::from("GRANT"), OsString::from(SECRET))]),
        Box::new(|| Err("maintenance credential revocation failed".into())),
    );
    let error = lease.release().expect_err("a failed revoke is reported");
    assert!(!error.contains(SECRET), "{error}");
}

#[test]
fn a_lease_never_shows_its_environment() {
    let count = Arc::new(AtomicUsize::new(0));
    let lease = counted_lease(&count);
    let shown = format!("{lease:?}");
    assert!(!shown.contains(SECRET), "{shown}");
    assert!(!shown.contains("launch-secret"), "{shown}");
    lease.release().expect("release");
}

struct Captured(Mutex<Vec<String>>);

impl log::Log for Captured {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        self.0.lock().unwrap().push(record.args().to_string());
    }

    fn flush(&self) {}
}

/// Opens leases whose revocation always fails.
struct UnrevokableLaunch;

const REVOKE_FAILED: &str = "maintenance grant revocation failed in this row";

impl MaintenanceLaunch for UnrevokableLaunch {
    fn open(&self, _project_id: &str, _timeout: Duration) -> Result<LaunchLease, String> {
        Ok(LaunchLease::with_release(
            ProviderEnvironment::from([(OsString::from("GRANT"), OsString::from(SECRET))]),
            Box::new(|| Err(REVOKE_FAILED.into())),
        ))
    }
}

/// The explicit release reports its failure to the pass, which logs it and goes on: both
/// projects are still reindexed and counted.
#[test]
fn a_release_failure_in_a_pass_is_logged_and_does_not_end_it() {
    static LOG: Captured = Captured(Mutex::new(Vec::new()));
    log::set_logger(&LOG).expect("the only logger of this binary");
    log::set_max_level(log::LevelFilter::Trace);
    let dir = TempDir::new().unwrap();
    let log = Log::default();
    let store = Store {
        log: Arc::clone(&log),
        projects: [ACTIVE, TARGET]
            .map(|id| IndexedProject {
                id: id.into(),
                root: Some(checkout(dir.path(), id)),
            })
            .into(),
    };
    let job = MaintenanceJob::new(
        Arc::new(store),
        Some(Arc::new(UnrevokableLaunch)),
        Some(Arc::new(Child {
            log: Arc::clone(&log),
            result: Reindex::Indexed,
        })),
        breaker(),
    );
    let report = job
        .pass(&JobCtx::new(Duration::from_secs(60)), &settings())
        .expect("a failed revoke does not end the pass");
    assert_eq!(report.reindexed, [ACTIVE.to_owned(), TARGET.to_owned()]);
    assert!(report.failed.is_empty(), "{:?}", report.failed);

    let logged = LOG.0.lock().unwrap().clone();
    for id in [ACTIVE, TARGET] {
        let expected = format!("Maintenance reindex launch lease could not be revoked for {id}");
        let count = logged.iter().filter(|line| **line == expected).count();
        assert_eq!(count, 1, "{id}: {logged:?}");
    }
    for line in &logged {
        assert!(!line.contains(REVOKE_FAILED), "{line}");
        assert!(!line.contains(SECRET), "{line}");
        assert!(!line.contains("launch-secret"), "{line}");
    }
}

/// A reindex child that waits for the test to let it exit.
struct HeldChild {
    log: Log,
    started: Mutex<Option<mpsc::Sender<()>>>,
    exit: Mutex<mpsc::Receiver<()>>,
    panic: bool,
}

impl Reindexer for HeldChild {
    fn reindex(&self, _root: &Path, _env: &ProviderEnvironment, _timeout: Duration) -> Reindex {
        push(&self.log, "child start");
        if let Some(started) = self.started.lock().unwrap().take() {
            started.send(()).unwrap();
        }
        let _ = self
            .exit
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10));
        push(&self.log, "child exit");
        if self.panic {
            panic!("reindex child panicked");
        }
        Reindex::Indexed
    }
}

/// Waits up to five seconds for `event` to be logged.
fn await_event(log: &Log, event: &str) {
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if events(log).iter().any(|logged| logged == event) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn held(
    dir: &TempDir,
    log: &Log,
    panic: bool,
) -> (Arc<MaintenanceJob>, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (started_tx, started_rx) = mpsc::channel();
    let (exit_tx, exit_rx) = mpsc::channel();
    let child = Arc::new(HeldChild {
        log: Arc::clone(log),
        started: Mutex::new(Some(started_tx)),
        exit: Mutex::new(exit_rx),
        panic,
    });
    (Arc::new(active_job(dir, log, child)), started_rx, exit_tx)
}

#[tokio::test]
async fn a_dropped_run_future_still_revokes_after_its_child() {
    let dir = TempDir::new().unwrap();
    let log = Log::default();
    let (job, started, exit) = held(&dir, &log, false);
    let (_stop_tx, stop_rx) = watch::channel(false);
    let slot = JobSlot::default();
    let run = run_blocking(
        &MAINTENANCE,
        &slot,
        Duration::from_secs(60),
        NativeStop(stop_rx),
        move |ctx| Ok(job.step(ctx, &settings())),
    );
    tokio::select! {
        _ = run => panic!("the run cannot finish while its child is held"),
        () = async {
            tokio::task::spawn_blocking(move || started.recv_timeout(Duration::from_secs(5)))
                .await
                .unwrap()
                .expect("the child started");
        } => {}
    }
    // The run future is gone; its child is still running on the job's thread.
    assert!(
        !events(&log)
            .iter()
            .any(|event| event.starts_with("release"))
    );
    exit.send(()).unwrap();
    await_event(&log, &format!("release {ACTIVE}"));
    assert_eq!(
        events(&log),
        [
            format!("open {ACTIVE}"),
            "child start".to_owned(),
            "child exit".to_owned(),
            format!("release {ACTIVE}"),
        ],
        "the dropped run revokes once, after its child"
    );
}

#[tokio::test]
async fn a_panicking_child_is_revoked_by_the_backstop() {
    let dir = TempDir::new().unwrap();
    let log = Log::default();
    let (job, _started, exit) = held(&dir, &log, true);
    exit.send(()).unwrap();
    let (_stop_tx, stop_rx) = watch::channel(false);
    let outcome = run_blocking(
        &MAINTENANCE,
        &JobSlot::default(),
        Duration::from_secs(60),
        NativeStop(stop_rx),
        move |ctx| Ok(job.step(ctx, &settings())),
    )
    .await;
    assert!(
        matches!(outcome, JobOutcome::Panicked),
        "{:?}",
        outcome_name(&outcome)
    );
    assert_eq!(
        events(&log),
        [
            format!("open {ACTIVE}"),
            "child start".to_owned(),
            "child exit".to_owned(),
            format!("release {ACTIVE}"),
        ],
        "an unwinding run still revokes once"
    );
}

fn outcome_name<T>(outcome: &JobOutcome<T>) -> &'static str {
    match outcome {
        JobOutcome::Completed(_) => "completed",
        JobOutcome::AlreadyRunning => "already running",
        JobOutcome::DeadlineExceeded(_) => "deadline exceeded",
        JobOutcome::Stopped => "stopped",
        JobOutcome::Panicked => "panicked",
        JobOutcome::Failed(_) => "failed",
    }
}
