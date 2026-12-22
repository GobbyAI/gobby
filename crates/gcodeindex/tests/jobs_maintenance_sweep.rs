//! The orphan sweep and graph adoption of the hourly maintenance pass against fake stores,
//! a fake launch, a fake reindexer and fake `gcode` commands, and the sweep's `gcode`
//! children against fake binaries. No hub, no daemon. Pins
//! src/gobby/code_index/maintenance.py:116, :130-133, :180-190, :240-337, :376, :380-482.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::UNIX_EPOCH;
use std::time::{Duration, SystemTime};

use gobby_code::node::hub::job_maintenance::ReconcileOutcome;
use gobby_codeindex::jobs::breaker::{BreakerLimits, BreakerState, Monotonic, SyncCircuitBreaker};
use gobby_codeindex::jobs::maintenance::{
    MaintenanceError, MaintenanceJob, MaintenanceLaunch, MaintenanceSettings, MaintenanceStore,
    PassReport, Reindex, Reindexer,
};
use gobby_codeindex::jobs::maintenance_launch::LaunchLease;
use gobby_codeindex::jobs::maintenance_sweep::{
    ClearOutcome, GRAPH_TIMEOUT, GcodeCliSweepCommands, LAUNCH_TIMEOUT, ListTarget,
    MaintenanceSweep, NamespaceLister, ProjectionStores, PurgeCounts, StoresReader, SweepCommands,
    SweepReport, SweepStore, VECTOR_TIMEOUT,
};
use gobby_codeindex::jobs::sync::{
    FailureKind, IndexedProject, ProjectionFailure, SharedBreaker, StoreError,
};
use gobby_codeindex::jobs::{Interrupted, JobCtx};
use gobby_core::child::ProviderEnvironment;
use gobby_core::installed_set::{native_bin_dir, native_bin_name};
use tempfile::TempDir;

type Log = Arc<Mutex<Vec<String>>>;

const P1: &str = "11111111-1111-4111-8111-111111111111";
const P2: &str = "22222222-2222-4222-8222-222222222222";
const O1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const O2: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const T1: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
const T2: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
const X: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
const SECRET: &str = "postgresql://gobby:hunter2@127.0.0.1:1/gobby";

const BOTH: ProjectionStores = ProjectionStores {
    graph: true,
    embedding: true,
};

fn settings() -> MaintenanceSettings {
    MaintenanceSettings {
        interval: Duration::from_secs(3600),
        index_timeout: Duration::from_secs(600),
    }
}

fn ctx() -> JobCtx {
    JobCtx::new(Duration::from_secs(60))
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn failure(kind: FailureKind) -> ProjectionFailure {
    ProjectionFailure::new(kind, "detail")
}

/// Appends `event` to the shared log.
fn appended(log: &Log, event: String) {
    log.lock().unwrap().push(event);
}

fn grant(env: &ProviderEnvironment) -> String {
    env.get(&OsString::from("GRANT"))
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn name(root: &Path) -> String {
    root.file_name().unwrap().to_string_lossy().into_owned()
}

// --- fakes ---

#[derive(Default)]
struct FakeStore {
    log: Log,
    projects: Mutex<Vec<IndexedProject>>,
    registry: Mutex<HashMap<String, (bool, bool)>>,
    failed_reconciles: Mutex<Vec<String>>,
}

impl MaintenanceStore for FakeStore {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError> {
        appended(&self.log, "list_projects".into());
        Ok(self.projects.lock().unwrap().clone())
    }

    fn registry_state(&self, project_id: &str) -> Result<(bool, bool), StoreError> {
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
        appended(&self.log, format!("reconcile {project_id} {reason}"));
        let failed = self
            .failed_reconciles
            .lock()
            .unwrap()
            .iter()
            .any(|id| id == project_id);
        Ok(if failed {
            ReconcileOutcome::Failed
        } else {
            ReconcileOutcome::Reconciled
        })
    }

    fn purge_missing_project(&self, project_id: &str) -> Result<(), StoreError> {
        appended(&self.log, format!("purge_missing {project_id}"));
        Ok(())
    }
}

struct FakeLaunch {
    log: Log,
    refuse: Mutex<Vec<String>>,
}

impl MaintenanceLaunch for FakeLaunch {
    fn open(&self, project_id: &str, timeout: Duration) -> Result<LaunchLease, String> {
        appended(
            &self.log,
            format!("launch {project_id} {}s", timeout.as_secs()),
        );
        if self
            .refuse
            .lock()
            .unwrap()
            .iter()
            .any(|id| id == project_id)
        {
            return Err(format!("grant refused: {SECRET}"));
        }
        Ok(
            ProviderEnvironment::from([(OsString::from("GRANT"), OsString::from(project_id))])
                .into(),
        )
    }
}

struct FakeReindexer {
    log: Log,
    results: Mutex<HashMap<String, Reindex>>,
}

impl Reindexer for FakeReindexer {
    fn reindex(&self, root: &Path, env: &ProviderEnvironment, _timeout: Duration) -> Reindex {
        let name = name(root);
        appended(&self.log, format!("reindex {name} grant={}", grant(env)));
        self.results
            .lock()
            .unwrap()
            .get(&name)
            .cloned()
            .unwrap_or(Reindex::Indexed)
    }
}

#[derive(Default)]
struct FakeSweepStore {
    log: Log,
    orphans: Mutex<Vec<String>>,
    /// Orphans whose purge finds them alive again.
    alive: Mutex<Vec<String>>,
    targets: Mutex<Vec<String>>,
    adopted: Mutex<Vec<String>>,
    /// Event prefixes that fail.
    failing: Mutex<Vec<String>>,
}

impl FakeSweepStore {
    fn record(&self, event: String) -> Result<(), StoreError> {
        let failing = self
            .failing
            .lock()
            .unwrap()
            .iter()
            .any(|prefix| event.starts_with(prefix.as_str()));
        appended(&self.log, event.clone());
        if failing {
            Err(StoreError::Other(format!("{event} failed: {SECRET}")))
        } else {
            Ok(())
        }
    }
}

impl SweepStore for FakeSweepStore {
    fn orphans(&self) -> Result<Vec<String>, StoreError> {
        self.record("orphans".into())?;
        Ok(self.orphans.lock().unwrap().clone())
    }

    fn purge_orphan(&self, project_id: &str) -> Result<Option<PurgeCounts>, StoreError> {
        self.record(format!("purge {project_id}"))?;
        if self.alive.lock().unwrap().iter().any(|id| id == project_id) {
            return Ok(None);
        }
        Ok(Some(PurgeCounts {
            files: 1,
            ..PurgeCounts::default()
        }))
    }

    fn graph_listing_targets(
        &self,
        active_local_ids: &[String],
    ) -> Result<Vec<String>, StoreError> {
        self.record(format!("targets {active_local_ids:?}"))?;
        Ok(self.targets.lock().unwrap().clone())
    }

    fn adopt_graph_projects(&self, project_ids: &[String]) -> Result<Vec<String>, StoreError> {
        self.record(format!("adopt {project_ids:?}"))?;
        Ok(self.adopted.lock().unwrap().clone())
    }
}

#[derive(Default)]
struct FakeCommands {
    log: Log,
    graph: Mutex<HashMap<String, ClearOutcome>>,
    vector: Mutex<HashMap<String, ClearOutcome>>,
    /// Keyed `root=<name>` or `id=<id>`; absent keys list nothing.
    listings: Mutex<HashMap<String, Result<Vec<String>, ProjectionFailure>>>,
}

impl SweepCommands for FakeCommands {
    fn graph_clear_orphan(
        &self,
        project_id: &str,
        env: &ProviderEnvironment,
        _cutoff: SystemTime,
        _cleanup_cutoff: SystemTime,
    ) -> ClearOutcome {
        appended(
            &self.log,
            format!("graph_clear {project_id} grant={}", grant(env)),
        );
        let outcome = self.graph.lock().unwrap().get(project_id).cloned();
        outcome.unwrap_or(ClearOutcome::Cleared)
    }

    fn vector_clear_orphan(&self, project_id: &str, env: &ProviderEnvironment) -> ClearOutcome {
        appended(
            &self.log,
            format!("vector_clear {project_id} grant={}", grant(env)),
        );
        let outcome = self.vector.lock().unwrap().get(project_id).cloned();
        outcome.unwrap_or(ClearOutcome::Cleared)
    }

    fn graph_projects(
        &self,
        target: ListTarget<'_>,
        env: &ProviderEnvironment,
    ) -> Result<Vec<String>, ProjectionFailure> {
        let key = match target {
            ListTarget::Root(root) => format!("root={}", name(root)),
            ListTarget::ProjectId(id) => format!("id={id}"),
        };
        appended(
            &self.log,
            format!("graph_projects {key} grant={}", grant(env)),
        );
        let listing = self.listings.lock().unwrap().get(&key).cloned();
        listing.unwrap_or_else(|| Ok(Vec::new()))
    }
}

#[derive(Clone, Default)]
struct Clock(Arc<AtomicU64>);

impl Clock {
    fn monotonic(&self) -> Monotonic {
        let millis = Arc::clone(&self.0);
        Arc::new(move || Duration::from_millis(millis.load(Ordering::SeqCst)))
    }
}

/// Admits every launch and stops the job at the first, as a lost lease does mid-sweep.
struct StoppingLaunch {
    ctx: JobCtx,
    opened: Mutex<Vec<String>>,
}

impl MaintenanceLaunch for StoppingLaunch {
    fn open(&self, project_id: &str, _timeout: Duration) -> Result<LaunchLease, String> {
        self.opened.lock().unwrap().push(project_id.to_owned());
        self.ctx.cancel();
        Ok(ProviderEnvironment::new().into())
    }
}

/// A stopped job finishes the orphan it is on and opens no launch for the next.
#[test]
fn a_stopped_job_sweeps_no_further_orphan() {
    let harness = Harness::new();
    harness.orphans(&[O1, O2]);

    let (outcome, opened) = harness.stopped_pass();

    assert!(matches!(
        outcome,
        Err(MaintenanceError::Interrupted(Interrupted::Stopped))
    ));
    assert_eq!(opened, strings(&[O1]));
    assert_eq!(harness.about(O2), Vec::<String>::new());
}

struct Harness {
    dir: TempDir,
    log: Log,
    store: Arc<FakeStore>,
    launch: Arc<FakeLaunch>,
    reindexer: Arc<FakeReindexer>,
    sweep_store: Arc<FakeSweepStore>,
    commands: Arc<FakeCommands>,
    stores: Arc<Mutex<ProjectionStores>>,
    /// The daemon lister's answer; `None` binds no lister.
    lister: Mutex<Option<Result<Vec<String>, String>>>,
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
            sweep_store: Arc::new(FakeSweepStore {
                log: Arc::clone(&log),
                ..FakeSweepStore::default()
            }),
            commands: Arc::new(FakeCommands {
                log: Arc::clone(&log),
                ..FakeCommands::default()
            }),
            stores: Arc::new(Mutex::new(BOTH)),
            lister: Mutex::new(None),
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
            log,
        }
    }

    /// A registered, active project `id` with its checkout at `<tmp>/<name>`.
    fn active(&self, id: &str, name: &str) {
        let root = self.dir.path().join(name);
        fs::create_dir_all(root.join(".gobby")).unwrap();
        fs::write(
            root.join(".gobby").join("project.json"),
            format!(r#"{{"id":"{id}","name":"x"}}"#),
        )
        .unwrap();
        self.add(id, Some(root), (true, false));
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

    fn orphans(&self, ids: &[&str]) {
        *self.sweep_store.orphans.lock().unwrap() = strings(ids);
    }

    fn stores(&self, graph: bool, embedding: bool) {
        *self.stores.lock().unwrap() = ProjectionStores { graph, embedding };
    }

    fn listing(&self, key: &str, result: Result<Vec<String>, ProjectionFailure>) {
        self.commands
            .listings
            .lock()
            .unwrap()
            .insert(key.into(), result);
    }

    fn sweep(&self, commands: bool) -> MaintenanceSweep {
        let stores = Arc::clone(&self.stores);
        let reader: StoresReader = Arc::new(move || *stores.lock().unwrap());
        let lister = self.lister.lock().unwrap().clone().map(|answer| {
            let log = Arc::clone(&self.log);
            let lister: NamespaceLister = Arc::new(move || {
                appended(&log, "daemon_lister".into());
                answer.clone()
            });
            lister
        });
        MaintenanceSweep::new(
            Arc::clone(&self.sweep_store) as Arc<dyn SweepStore>,
            commands.then(|| Arc::clone(&self.commands) as Arc<dyn SweepCommands>),
            reader,
            lister,
        )
    }

    fn job_with(&self, launch: bool, commands: bool) -> MaintenanceJob {
        MaintenanceJob::new(
            Arc::clone(&self.store) as Arc<dyn MaintenanceStore>,
            launch.then(|| Arc::clone(&self.launch) as Arc<dyn MaintenanceLaunch>),
            Some(Arc::clone(&self.reindexer) as Arc<dyn Reindexer>),
            Arc::clone(&self.breaker),
        )
        .with_sweep(self.sweep(commands))
    }

    fn pass(&self) -> PassReport {
        self.job_with(true, true)
            .pass(&ctx(), &settings())
            .expect("pass")
    }

    fn events(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn count(&self, event: &str) -> usize {
        self.events().iter().filter(|seen| *seen == event).count()
    }

    /// A pass whose launch stops the job as it opens.
    fn stopped_pass(&self) -> (Result<PassReport, MaintenanceError>, Vec<String>) {
        let launch = Arc::new(StoppingLaunch {
            ctx: ctx(),
            opened: Mutex::default(),
        });
        let outcome = MaintenanceJob::new(
            Arc::clone(&self.store) as Arc<dyn MaintenanceStore>,
            Some(Arc::clone(&launch) as Arc<dyn MaintenanceLaunch>),
            Some(Arc::clone(&self.reindexer) as Arc<dyn Reindexer>),
            Arc::clone(&self.breaker),
        )
        .with_sweep(self.sweep(true))
        .pass(&launch.ctx, &settings());
        let opened = launch.opened.lock().unwrap().clone();
        (outcome, opened)
    }

    /// Events that name `id`.
    fn about(&self, id: &str) -> Vec<String> {
        self.events()
            .into_iter()
            .filter(|event| event.contains(id))
            .collect()
    }

    fn breaker_state(&self) -> BreakerState {
        self.breaker.lock().unwrap().state()
    }
}

// --- the orphan sweep (maintenance.py:380-482) ---

#[test]
fn orphans_are_cleared_and_purged_under_their_own_launch_before_the_projects_are_listed() {
    let h = Harness::new();
    h.orphans(&[O1]);

    let report = h.pass();

    assert_eq!(
        h.events()[..6],
        [
            "orphans".to_owned(),
            format!("launch {O1} 60s"),
            format!("graph_clear {O1} grant={O1}"),
            format!("vector_clear {O1} grant={O1}"),
            format!("purge {O1}"),
            "list_projects".to_owned(),
        ]
    );
    assert_eq!(report.sweep.purged, [O1]);
    assert_eq!(LAUNCH_TIMEOUT, Duration::from_secs(60));
}

#[test]
fn a_disabled_store_is_not_cleared_and_the_orphan_is_kept() {
    for (graph, embedding, clear) in [(true, false, "graph_clear"), (false, true, "vector_clear")] {
        let h = Harness::new();
        h.stores(graph, embedding);
        h.orphans(&[O1]);

        let report = h.pass();

        assert_eq!(
            h.about(O1),
            [
                format!("launch {O1} 60s"),
                format!("{clear} {O1} grant={O1}")
            ],
            "graph={graph} embedding={embedding}"
        );
        assert_eq!(report.sweep.kept, [O1]);
        assert!(report.sweep.purged.is_empty());
    }
}

#[test]
fn with_both_stores_disabled_nothing_is_swept() {
    let h = Harness::new();
    h.stores(false, false);
    h.orphans(&[O1]);

    let report = h.pass();

    assert_eq!(h.count("orphans"), 0);
    assert!(h.about(O1).is_empty());
    assert_eq!(report.sweep, SweepReport::default());
}

/// A named difference: Python still listed namespaces through the daemon with no launch.
#[test]
fn without_a_launch_or_a_gcode_the_sweep_does_nothing_at_all() {
    for (launch, commands) in [(false, true), (true, false)] {
        let h = Harness::new();
        h.orphans(&[O1]);
        *h.sweep_store.targets.lock().unwrap() = strings(&[T1]);
        *h.lister.lock().unwrap() = Some(Ok(strings(&[X])));
        *h.sweep_store.adopted.lock().unwrap() = strings(&[X]);

        let report = h
            .job_with(launch, commands)
            .pass(&ctx(), &settings())
            .expect("pass");

        assert_eq!(
            h.events(),
            ["list_projects"],
            "launch={launch} commands={commands}"
        );
        assert_eq!(report.sweep, SweepReport::default());
    }
}

#[test]
fn an_orphan_that_came_back_alive_is_skipped_and_the_sweep_goes_on() {
    let h = Harness::new();
    h.orphans(&[O1, O2]);
    h.commands
        .graph
        .lock()
        .unwrap()
        .insert(O1.into(), ClearOutcome::NoLongerOrphaned);

    let report = h.pass();

    assert_eq!(
        h.about(O1),
        [
            format!("launch {O1} 60s"),
            format!("graph_clear {O1} grant={O1}")
        ]
    );
    assert_eq!(report.sweep.revived, [O1]);
    assert_eq!(report.sweep.purged, [O2]);
}

#[test]
fn a_vector_clear_that_finds_the_orphan_alive_skips_it() {
    let h = Harness::new();
    h.orphans(&[O1]);
    h.commands
        .vector
        .lock()
        .unwrap()
        .insert(O1.into(), ClearOutcome::NoLongerOrphaned);

    let report = h.pass();

    assert_eq!(h.count(&format!("purge {O1}")), 0);
    assert_eq!(report.sweep.revived, [O1]);
}

#[test]
fn a_purge_that_finds_the_orphan_alive_counts_no_purge() {
    let h = Harness::new();
    h.orphans(&[O1]);
    h.sweep_store.alive.lock().unwrap().push(O1.into());

    let report = h.pass();

    assert_eq!(h.count(&format!("purge {O1}")), 1);
    assert_eq!(report.sweep.revived, [O1]);
    assert!(report.sweep.purged.is_empty());
}

/// Security pin: a refused orphan check (42501, no or another project's binding) is a
/// failure, and the sweep never clears that project any other way.
#[test]
fn a_refused_orphan_check_is_a_failure_with_no_unguarded_fallback() {
    let h = Harness::new();
    h.orphans(&[O1, O2]);
    h.commands.graph.lock().unwrap().insert(
        O1.into(),
        ClearOutcome::Failed(ProjectionFailure::new(
            FailureKind::Command,
            r#"gcode exited 1: {"error":"claims_mismatch"}"#,
        )),
    );

    let report = h.pass();

    assert_eq!(
        h.about(O1),
        [
            format!("launch {O1} 60s"),
            format!("graph_clear {O1} grant={O1}")
        ]
    );
    assert_eq!(report.sweep.failed, [O1]);
    assert_eq!(report.sweep.purged, [O2]);
}

#[test]
fn a_failed_vector_clear_keeps_the_orphan_for_the_next_pass() {
    let h = Harness::new();
    h.orphans(&[O1]);
    h.commands.vector.lock().unwrap().insert(
        O1.into(),
        ClearOutcome::Failed(failure(FailureKind::Timeout)),
    );

    let report = h.pass();

    assert_eq!(h.count(&format!("purge {O1}")), 0);
    assert_eq!(report.sweep.failed, [O1]);
}

#[test]
fn a_refused_launch_fails_that_orphan_and_the_sweep_goes_on() {
    let h = Harness::new();
    h.orphans(&[O1, O2]);
    h.launch.refuse.lock().unwrap().push(O1.into());

    let report = h.pass();

    assert_eq!(h.about(O1), [format!("launch {O1} 60s")]);
    assert_eq!(report.sweep.failed, [O1]);
    assert_eq!(report.sweep.purged, [O2]);
}

#[test]
fn a_failed_purge_keeps_the_orphan_and_the_sweep_goes_on() {
    let h = Harness::new();
    h.orphans(&[O1, O2]);
    h.sweep_store
        .failing
        .lock()
        .unwrap()
        .push(format!("purge {O1}"));

    let report = h.pass();

    assert_eq!(report.sweep.failed, [O1]);
    assert_eq!(report.sweep.purged, [O2]);
}

#[test]
fn an_orphan_list_error_stops_the_pass() {
    let h = Harness::new();
    h.sweep_store.failing.lock().unwrap().push("orphans".into());

    let outcome = h.job_with(true, true).pass(&ctx(), &settings());

    assert!(
        matches!(outcome, Err(MaintenanceError::Store(_))),
        "{outcome:?}"
    );
    assert_eq!(h.count("list_projects"), 0);
}

/// maintenance.py:370-376: only a reconciled selector with no registry row sweeps again.
#[test]
fn an_unregistered_selector_reconciled_away_sweeps_again() {
    let h = Harness::new();
    // Unregistered and reconciled: sweeps.
    h.add(P1, None, (false, false));
    // Registered with no root: missing_root, no sweep.
    h.add(P2, None, (true, false));
    // Unregistered but its reconcile failed: no sweep.
    h.add(O2, None, (false, false));
    h.store.failed_reconciles.lock().unwrap().push(O2.into());
    h.stores(false, true);

    h.pass();

    let events = h.events();
    let reconciled = events
        .iter()
        .position(|event| *event == format!("reconcile {P1} unregistered"))
        .expect("reconcile");
    assert_eq!(events[reconciled + 1], "orphans");
    assert_eq!(h.count("orphans"), 2);
}

// --- the graph listing (maintenance.py:130-133, :180-190, :240-326) ---

#[test]
fn the_graph_is_listed_once_under_the_first_active_projects_own_launch() {
    let h = Harness::new();
    h.active(P1, "a");
    h.active(P2, "b");
    h.listing("root=a", Ok(strings(&[X])));

    h.pass();

    assert_eq!(
        h.events(),
        [
            "orphans".to_owned(),
            "list_projects".to_owned(),
            format!("launch {P1} 600s"),
            "reindex a grant=".to_owned() + P1,
            format!("graph_projects root=a grant={P1}"),
            format!("launch {P2} 600s"),
            "reindex b grant=".to_owned() + P2,
            format!("adopt {:?}", strings(&[X])),
        ]
    );
}

/// Python lists whenever `maintenance_index` returned, a project gcode no longer knows
/// included (listed before its purge).
#[test]
fn a_busy_or_failed_reindex_still_lists_the_graph() {
    for outcome in [
        Reindex::Busy,
        Reindex::Failed(failure(FailureKind::Command)),
        Reindex::Failed(failure(FailureKind::Timeout)),
        Reindex::Failed(failure(FailureKind::ProjectNotFound)),
    ] {
        let h = Harness::new();
        h.active(P1, "a");
        h.reindexer
            .results
            .lock()
            .unwrap()
            .insert("a".into(), outcome.clone());

        h.pass();

        assert_eq!(
            h.count(&format!("graph_projects root=a grant={P1}")),
            1,
            "{outcome:?}"
        );
        assert_eq!(h.count("targets []"), 0, "{outcome:?}");
    }
}

#[test]
fn a_reindex_that_could_not_run_leaves_the_listing_to_the_next_active_project() {
    let h = Harness::new();
    h.active(P1, "a");
    h.active(P2, "b");
    h.reindexer.results.lock().unwrap().insert(
        "a".into(),
        Reindex::Failed(failure(FailureKind::Unavailable)),
    );

    h.pass();

    assert_eq!(h.count(&format!("graph_projects root=a grant={P1}")), 0);
    assert_eq!(h.count(&format!("graph_projects root=b grant={P2}")), 1);
}

/// Unreachable daemon config opens the breaker: no active project lists, and the rootless
/// targets, every active project excluded, meet the open breaker, so the daemon lists.
#[test]
fn unreachable_daemon_config_lists_nothing_under_a_launch_and_the_daemon_lists() {
    let h = Harness::new();
    h.active(P1, "a");
    h.active(P2, "b");
    h.reindexer.results.lock().unwrap().insert(
        "a".into(),
        Reindex::Failed(failure(FailureKind::ConfigUnavailable)),
    );
    *h.sweep_store.targets.lock().unwrap() = strings(&[T1]);
    *h.lister.lock().unwrap() = Some(Ok(strings(&[X])));

    h.pass();

    assert_eq!(h.count(&format!("graph_projects root=a grant={P1}")), 0);
    assert_eq!(h.count(&format!("targets {:?}", strings(&[P1, P2]))), 1);
    assert!(h.about(T1).is_empty(), "{:?}", h.events());
    assert_eq!(h.count("daemon_lister"), 1);
    assert_eq!(h.count(&format!("adopt {:?}", strings(&[X]))), 1);
}

/// The listing's flag is spent before it runs: a failed listing under an active launch
/// lists none, with no second try and no rootless fallback this pass.
#[test]
fn a_failed_listing_under_an_active_launch_adopts_nothing_this_pass() {
    let h = Harness::new();
    h.active(P1, "a");
    h.active(P2, "b");
    h.listing("root=a", Err(failure(FailureKind::FalkorTransport)));
    *h.lister.lock().unwrap() = Some(Ok(strings(&[X])));

    h.pass();

    assert_eq!(h.count(&format!("graph_projects root=b grant={P2}")), 0);
    assert!(
        !h.events().iter().any(|event| event.starts_with("targets")
            || event.starts_with("adopt")
            || event == "daemon_lister"),
        "{:?}",
        h.events()
    );
}

#[test]
fn with_no_active_listing_the_rootless_targets_are_tried_in_order() {
    let h = Harness::new();
    *h.sweep_store.targets.lock().unwrap() = strings(&[T1, T2]);
    h.launch.refuse.lock().unwrap().push(T1.into());
    h.listing(&format!("id={T2}"), Ok(strings(&[X])));

    h.pass();

    assert_eq!(
        h.events()[2..],
        [
            "targets []".to_owned(),
            format!("launch {T1} 60s"),
            format!("launch {T2} 60s"),
            format!("graph_projects id={T2} grant={T2}"),
            format!("adopt {:?}", strings(&[X])),
        ]
    );
    assert_eq!(h.breaker_state(), BreakerState::Closed);
}

#[test]
fn an_active_project_that_did_not_list_is_no_rootless_target() {
    let h = Harness::new();
    h.active(P1, "a");
    h.launch.refuse.lock().unwrap().push(P1.into());

    h.pass();

    assert_eq!(h.count(&format!("targets {:?}", strings(&[P1]))), 1);
}

#[test]
fn a_failed_admitted_rootless_listing_adopts_nothing_this_pass() {
    for (kind, state) in [
        (FailureKind::Command, BreakerState::Closed),
        (FailureKind::ConfigUnavailable, BreakerState::Open),
    ] {
        let h = Harness::new();
        *h.sweep_store.targets.lock().unwrap() = strings(&[T1, T2]);
        h.listing(&format!("id={T1}"), Err(failure(kind.clone())));
        *h.lister.lock().unwrap() = Some(Ok(strings(&[X])));

        h.pass();

        assert!(h.about(T2).is_empty(), "{kind:?}: {:?}", h.events());
        assert_eq!(h.count("daemon_lister"), 0, "{kind:?}");
        assert!(
            !h.events().iter().any(|event| event.starts_with("adopt")),
            "{kind:?}"
        );
        assert_eq!(h.breaker_state(), state, "{kind:?}");
    }
}

#[test]
fn with_no_target_or_no_admitted_launch_the_daemon_lists() {
    for (targets, refused) in [(vec![], vec![]), (strings(&[T1]), strings(&[T1]))] {
        let h = Harness::new();
        *h.sweep_store.targets.lock().unwrap() = targets.clone();
        *h.launch.refuse.lock().unwrap() = refused;
        *h.lister.lock().unwrap() = Some(Ok(strings(&[X])));

        h.pass();

        assert_eq!(h.count("daemon_lister"), 1, "{targets:?}");
        assert_eq!(
            h.count(&format!("adopt {:?}", strings(&[X]))),
            1,
            "{targets:?}"
        );
    }
}

#[test]
fn a_failed_or_absent_daemon_lister_adopts_nothing() {
    for answer in [Some(Err(format!("graph down: {SECRET}"))), None] {
        let h = Harness::new();
        *h.lister.lock().unwrap() = answer.clone();

        h.pass();

        assert!(
            !h.events().iter().any(|event| event.starts_with("adopt")),
            "{answer:?}: {:?}",
            h.events()
        );
    }
}

#[test]
fn an_open_breaker_stops_the_rootless_targets_and_the_daemon_lists() {
    let h = Harness::new();
    h.breaker.lock().unwrap().record_failure();
    *h.sweep_store.targets.lock().unwrap() = strings(&[T1]);
    *h.lister.lock().unwrap() = Some(Ok(Vec::new()));

    h.pass();

    assert!(h.about(T1).is_empty(), "{:?}", h.events());
    assert_eq!(h.count("daemon_lister"), 1);
}

#[test]
fn with_the_graph_store_disabled_nothing_is_listed_or_adopted() {
    let h = Harness::new();
    h.stores(false, true);
    h.active(P1, "a");
    *h.lister.lock().unwrap() = Some(Ok(strings(&[X])));

    h.pass();

    assert_eq!(h.count("orphans"), 1);
    assert!(
        !h.events()
            .iter()
            .any(|event| event.starts_with("graph_projects")
                || event.starts_with("targets")
                || event.starts_with("adopt")
                || event == "daemon_lister"),
        "{:?}",
        h.events()
    );
}

// --- adoption (maintenance.py:329-337) ---

#[test]
fn adopted_namespaces_are_swept_in_the_same_pass() {
    let h = Harness::new();
    *h.lister.lock().unwrap() = Some(Ok(strings(&[X])));
    *h.sweep_store.adopted.lock().unwrap() = strings(&[X]);

    let report = h.pass();

    let events = h.events();
    assert_eq!(
        events[events.len() - 2..],
        [format!("adopt {:?}", strings(&[X])), "orphans".to_owned()]
    );
    assert_eq!(report.sweep.adopted, [X]);
}

#[test]
fn nothing_adopted_sweeps_nothing_more() {
    let h = Harness::new();
    *h.lister.lock().unwrap() = Some(Ok(strings(&[X])));

    h.pass();

    assert_eq!(h.count("orphans"), 1);
}

#[test]
fn an_adoption_error_stops_the_pass() {
    let h = Harness::new();
    *h.lister.lock().unwrap() = Some(Ok(strings(&[X])));
    h.sweep_store.failing.lock().unwrap().push("adopt".into());

    let outcome = h.job_with(true, true).pass(&ctx(), &settings());

    assert!(
        matches!(outcome, Err(MaintenanceError::Store(_))),
        "{outcome:?}"
    );
}

// --- the sweep's `gcode` children (gcode_gateway.py:313-348, :380-407) ---

// These fixtures execute a chmod'd POSIX shell script as gcode.
#[cfg(unix)]
fn fake_gcode(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("gcode");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake gcode");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod fake gcode");
    path
}

#[cfg(unix)]
#[test]
fn orphan_graph_deadline_retains_authority_and_retries() {
    let harness = Harness::new();
    harness.orphans(&[O1]);
    let binary = fake_gcode(
        harness.dir.path(),
        r#"case "$1 $2" in
'graph clear')
    dir="${0%/*}"
    if [ ! -f "$dir/first-deadline" ]; then
        printf '%s\n' "$GOBBY_GCODE_ORPHAN_GRAPH_DEADLINE_MS" > "$dir/first-deadline"
        printf '%s\n' "$GOBBY_GCODE_ORPHAN_GRAPH_CLEANUP_DEADLINE_MS" > "$dir/cleanup-deadline"
        printf '%s\n' '{"success":false,"code":"code_graph_cleanup_deferred"}'
        exit 0
    fi
    ;;
'vector clear') touch "${0%/*}/vector-cleared" ;;
*) exit 9 ;;
esac
printf '%s\n' '{"success":true}'"#,
    );
    let sweep = MaintenanceSweep::new(
        Arc::clone(&harness.sweep_store) as Arc<dyn SweepStore>,
        Some(Arc::new(GcodeCliSweepCommands::new(binary))),
        Arc::new(|| BOTH),
        Some(Arc::new(|| Ok(Vec::new()))),
    );
    let job = MaintenanceJob::new(
        Arc::clone(&harness.store) as Arc<dyn MaintenanceStore>,
        Some(Arc::clone(&harness.launch) as Arc<dyn MaintenanceLaunch>),
        None,
        Arc::clone(&harness.breaker),
    )
    .with_sweep(sweep);
    let settings = MaintenanceSettings {
        index_timeout: Duration::from_secs(8),
        ..settings()
    };
    let started = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let first = job.pass(&ctx(), &settings).expect("deferred pass");
    let finished = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();

    assert!(
        first.sweep.failed.is_empty(),
        "an expired cooperative slice must be retryable rather than a command failure"
    );
    assert!(first.sweep.purged.is_empty());
    assert!(first.sweep.deferred.contains(O1));
    assert_eq!(harness.count(&format!("purge {O1}")), 0);
    assert!(!harness.dir.path().join("vector-cleared").exists());
    let deadline: u128 = fs::read_to_string(harness.dir.path().join("first-deadline"))
        .expect("the graph child ran")
        .trim()
        .parse()
        .expect("the graph child must receive an absolute cutoff in milliseconds");
    assert!(deadline > started.as_millis());
    assert!(deadline <= (finished + settings.index_timeout / 2).as_millis());
    let cleanup: u128 = fs::read_to_string(harness.dir.path().join("cleanup-deadline"))
        .expect("the graph child recorded its cleanup cutoff")
        .trim()
        .parse()
        .expect("the graph child must receive its own cleanup cutoff");
    assert_eq!(cleanup - deadline, (settings.index_timeout / 2).as_millis());

    let second = job.pass(&ctx(), &settings).expect("retry pass");
    assert_eq!(second.sweep.purged, [O1]);
    assert!(harness.dir.path().join("vector-cleared").exists());
    assert_eq!(harness.count(&format!("purge {O1}")), 1);
}

fn synthetic_graph_clear(
    commands: &GcodeCliSweepCommands,
    env: &ProviderEnvironment,
) -> ClearOutcome {
    let now = SystemTime::now();
    commands.graph_clear_orphan(O1, env, now + GRAPH_TIMEOUT / 2, now + GRAPH_TIMEOUT)
}

/// A fake `gcode` that records its argv and the launch's marker, then runs `then`.
#[cfg(unix)]
fn recording(dir: &Path, then: &str) -> (GcodeCliSweepCommands, ProviderEnvironment) {
    let body = format!(
        r#"printf '%s\n' "$@" > "$SWEEP_RECORD"
printf 'marker=%s\n' "$SWEEP_MARKER" >> "$SWEEP_RECORD"
{then}"#
    );
    let env = ProviderEnvironment::from([
        (
            OsString::from("SWEEP_RECORD"),
            dir.join("record").into_os_string(),
        ),
        (OsString::from("SWEEP_MARKER"), OsString::from("granted")),
    ]);
    (GcodeCliSweepCommands::new(fake_gcode(dir, &body)), env)
}

#[cfg(unix)]
fn recorded(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("record"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[cfg(unix)]
const CLEARED: &str = r#"echo '{"success":true,"action":"clear"}'"#;

#[test]
fn installed_sweep_commands_run_the_managed_gcode() {
    let commands = GcodeCliSweepCommands::installed().expect("a home");

    assert_eq!(
        commands.binary(),
        native_bin_dir()
            .expect("a home")
            .join(native_bin_name("gcode"))
    );
    assert_eq!(GRAPH_TIMEOUT, Duration::from_secs(30));
    assert_eq!(VECTOR_TIMEOUT, Duration::from_secs(120));
}

#[cfg(unix)]
#[test]
fn the_graph_clear_is_orphan_only_with_its_value_in_flag_form() {
    let dir = TempDir::new().unwrap();
    let (commands, env) = recording(dir.path(), CLEARED);

    let outcome = synthetic_graph_clear(&commands, &env);

    assert_eq!(outcome, ClearOutcome::Cleared);
    assert_eq!(
        recorded(dir.path()),
        [
            "graph".to_owned(),
            "clear".to_owned(),
            format!("--project-id={O1}"),
            "--orphan-only".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
            "marker=granted".to_owned(),
        ]
    );
}

#[cfg(unix)]
#[test]
fn the_vector_clear_drops_the_collection_orphan_only_with_its_value_in_flag_form() {
    let dir = TempDir::new().unwrap();
    let (commands, env) = recording(dir.path(), CLEARED);

    let outcome = commands.vector_clear_orphan(O1, &env);

    assert_eq!(outcome, ClearOutcome::Cleared);
    assert_eq!(
        recorded(dir.path()),
        [
            "vector".to_owned(),
            "clear".to_owned(),
            format!("--project-id={O1}"),
            "--drop-collection".to_owned(),
            "--orphan-only".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
            "marker=granted".to_owned(),
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_graph_listing_passes_its_root_or_id_as_one_flag_form_argument() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("checkout");
    let then = format!(r#"echo '{{"project_ids":["{X}"]}}'"#);
    let (commands, env) = recording(dir.path(), &then);
    let hostile = "--format=text";

    let by_root = commands.graph_projects(ListTarget::Root(&root), &env);
    let root_argv = recorded(dir.path());
    let by_id = commands.graph_projects(ListTarget::ProjectId(hostile), &env);
    let id_argv = recorded(dir.path());

    assert_eq!(by_root, Ok(strings(&[X])));
    assert_eq!(
        root_argv,
        [
            "graph".to_owned(),
            "projects".to_owned(),
            format!("--project={}", root.display()),
            "--format".to_owned(),
            "json".to_owned(),
            "marker=granted".to_owned(),
        ]
    );
    assert_eq!(by_id, Ok(strings(&[X])));
    assert_eq!(
        id_argv,
        [
            "graph".to_owned(),
            "projects".to_owned(),
            format!("--project-id={hostile}"),
            "--format".to_owned(),
            "json".to_owned(),
            "marker=granted".to_owned(),
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_clear_reporting_failure_on_success_exit_is_a_failure() {
    let dir = TempDir::new().unwrap();
    let (commands, env) = recording(
        dir.path(),
        r#"echo '{"success":false,"error":"graph store unavailable"}'"#,
    );

    for outcome in [
        synthetic_graph_clear(&commands, &env),
        commands.vector_clear_orphan(O1, &env),
    ] {
        assert!(matches!(outcome, ClearOutcome::Failed(_)), "{outcome:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_clear_refused_because_the_project_came_back_alive_is_no_longer_orphaned() {
    let dir = TempDir::new().unwrap();
    let (commands, env) = recording(
        dir.path(),
        &format!(
            r#"echo '{{"error":"code_project_no_longer_orphaned","message":"code-index project {O1} is no longer orphaned"}}' >&2
exit 1"#
        ),
    );

    assert_eq!(
        synthetic_graph_clear(&commands, &env),
        ClearOutcome::NoLongerOrphaned
    );
    assert_eq!(
        commands.vector_clear_orphan(O1, &env),
        ClearOutcome::NoLongerOrphaned
    );
}

#[cfg(unix)]
#[test]
fn a_refused_orphan_check_is_a_failure_without_its_credentials() {
    let dir = TempDir::new().unwrap();
    let (commands, env) = recording(
        dir.path(),
        &format!(
            r#"echo 'connect {SECRET} failed' >&2
echo '{{"error":"claims_mismatch"}}' >&2
exit 1"#
        ),
    );

    let outcome = synthetic_graph_clear(&commands, &env);

    let ClearOutcome::Failed(failure) = outcome else {
        panic!("expected a failure, got {outcome:?}");
    };
    assert!(!failure.detail.contains("hunter2"), "{}", failure.detail);
}

#[cfg(unix)]
#[test]
fn a_listing_without_a_string_list_of_project_ids_is_a_failure() {
    for then in [
        r#"echo '{"project_ids":[1]}'"#,
        r#"echo '{"project_ids":"x"}'"#,
        r#"echo '{}'"#,
        r#"echo '[]'"#,
        "echo 'not json'",
        "echo '{\"error\":\"x\"}' >&2\nexit 1",
    ] {
        let dir = TempDir::new().unwrap();
        let (commands, env) = recording(dir.path(), then);

        let outcome = commands.graph_projects(ListTarget::ProjectId(T1), &env);

        assert!(outcome.is_err(), "{then}: {outcome:?}");
    }
}

#[test]
fn a_missing_binary_is_an_unavailable_failure() {
    let dir = TempDir::new().unwrap();
    let commands = GcodeCliSweepCommands::new(dir.path().join("absent-gcode"));
    let env = ProviderEnvironment::new();

    let ClearOutcome::Failed(failure) = synthetic_graph_clear(&commands, &env) else {
        panic!("expected a failure");
    };
    assert_eq!(failure.kind, FailureKind::Unavailable);
    let listing = commands.graph_projects(ListTarget::ProjectId(T1), &env);
    assert_eq!(
        listing.map_err(|failure| failure.kind),
        Err(FailureKind::Unavailable)
    );
}
