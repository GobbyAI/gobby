//! The sync worker against a fake store, a fake projector and a recording sleeper: no
//! database, no projection backend and no real backoff sleeps. Pins
//! src/gobby/code_index/sync_worker.py.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use gobby_codeindex::jobs::breaker::{BreakerLimits, BreakerState, Monotonic, SyncCircuitBreaker};
use gobby_codeindex::jobs::sync::{
    FailureKind, IndexedFile, IndexedProject, PassError, PendingQuery, PinnedFile,
    ProjectionFailure, Projector, SharedBreaker, Sleeper, StoreError, SyncSettings, SyncStore,
    SyncWorker, ThreadSleeper,
};
use gobby_codeindex::jobs::{Interrupted, JobCtx};
use tempfile::TempDir;

type Log = Arc<Mutex<Vec<String>>>;

const ONE: Duration = Duration::from_secs(1);
const TWO: Duration = Duration::from_secs(2);

#[derive(Default)]
struct FakeStore {
    log: Log,
    projects: Mutex<Vec<IndexedProject>>,
    pending: Mutex<HashMap<String, Vec<IndexedFile>>>,
    pins: Mutex<HashMap<String, Vec<PinnedFile>>>,
    records: Mutex<HashMap<String, IndexedFile>>,
    fail: Mutex<HashSet<String>>,
    pool_down: AtomicBool,
}

impl FakeStore {
    fn record(&self, event: String) -> Result<(), StoreError> {
        let failing = self.fail.lock().unwrap().contains(&event);
        self.log.lock().unwrap().push(event.clone());
        if failing {
            Err(StoreError::Other(format!("{event} failed")))
        } else {
            Ok(())
        }
    }

    fn fail_on(&self, event: &str) {
        self.fail.lock().unwrap().insert(event.to_string());
    }

    fn forget(&self, file_path: &str) {
        self.records.lock().unwrap().remove(file_path);
    }
}

impl SyncStore for FakeStore {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError> {
        if self.pool_down.load(Ordering::SeqCst) {
            return Err(StoreError::PoolUnavailable("hub pool unavailable".into()));
        }
        self.record("list_projects".into())?;
        Ok(self.projects.lock().unwrap().clone())
    }

    fn pending_files(
        &self,
        project_id: &str,
        query: PendingQuery,
    ) -> Result<Vec<IndexedFile>, StoreError> {
        self.record(format!(
            "pending_files {project_id} {} {} {}",
            query.limit, query.vectors, query.graph
        ))?;
        Ok(self
            .pending
            .lock()
            .unwrap()
            .get(project_id)
            .cloned()
            .unwrap_or_default())
    }

    fn pending_pins(
        &self,
        project_id: &str,
        query: PendingQuery,
    ) -> Result<Vec<PinnedFile>, StoreError> {
        self.record(format!(
            "pending_pins {project_id} {} {} {}",
            query.limit, query.vectors, query.graph
        ))?;
        Ok(self
            .pins
            .lock()
            .unwrap()
            .get(project_id)
            .cloned()
            .unwrap_or_default())
    }

    fn get_file(
        &self,
        _project_id: &str,
        file_path: &str,
    ) -> Result<Option<IndexedFile>, StoreError> {
        self.record(format!("get_file {file_path}"))?;
        Ok(self.records.lock().unwrap().get(file_path).cloned())
    }

    fn mark_vector_attempted(&self, file_id: &str) -> Result<(), StoreError> {
        self.record(format!("mark_vector_attempted {file_id}"))
    }

    fn mark_graph_attempted(&self, file_id: &str) -> Result<(), StoreError> {
        self.record(format!("mark_graph_attempted {file_id}"))
    }

    fn requeue_vector(&self, file_id: &str) -> Result<(), StoreError> {
        self.record(format!("requeue_vector {file_id}"))
    }

    fn requeue_graph(&self, file_id: &str) -> Result<(), StoreError> {
        self.record(format!("requeue_graph {file_id}"))
    }

    fn mark_graph_synced(&self, file: &IndexedFile) -> Result<(), StoreError> {
        self.record(format!("mark_graph_synced {}", file.id))
    }

    fn purge_missing_project(&self, project_id: &str, _root: &Path) -> Result<(), StoreError> {
        self.record(format!("purge {project_id}"))
    }
}

type Hook = Box<dyn FnMut(&str) + Send>;

#[derive(Default)]
struct FakeProjector {
    log: Log,
    vector: Mutex<VecDeque<Result<(), ProjectionFailure>>>,
    graph: Mutex<VecDeque<Result<(), ProjectionFailure>>>,
    timeouts: Mutex<Vec<Duration>>,
    on_call: Mutex<Option<Hook>>,
    hold_for: AtomicUsize,
    reached: AtomicBool,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl FakeProjector {
    fn call(
        &self,
        kind: &str,
        file_path: &str,
        timeout: Duration,
    ) -> Result<(), ProjectionFailure> {
        let event = format!("{kind} {file_path}");
        self.log.lock().unwrap().push(event.clone());
        self.timeouts.lock().unwrap().push(timeout);
        if let Some(hook) = self.on_call.lock().unwrap().as_mut() {
            hook(&event);
        }
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        let hold = self.hold_for.load(Ordering::SeqCst);
        if hold > 0 && now >= hold {
            self.reached.store(true, Ordering::SeqCst);
        }
        let start = Instant::now();
        while hold > 0
            && !self.reached.load(Ordering::SeqCst)
            && start.elapsed() < Duration::from_millis(500)
        {
            thread::sleep(Duration::from_millis(1));
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        let queue = if kind == "vector" {
            &self.vector
        } else {
            &self.graph
        };
        queue.lock().unwrap().pop_front().unwrap_or(Ok(()))
    }

    fn script_vector(&self, results: Vec<Result<(), ProjectionFailure>>) {
        self.vector.lock().unwrap().extend(results);
    }

    fn script_graph(&self, results: Vec<Result<(), ProjectionFailure>>) {
        self.graph.lock().unwrap().extend(results);
    }

    fn hook(&self, hook: impl FnMut(&str) + Send + 'static) {
        *self.on_call.lock().unwrap() = Some(Box::new(hook));
    }
}

impl Projector for FakeProjector {
    fn sync_vector(
        &self,
        _root: &Path,
        file_path: &str,
        timeout: Duration,
    ) -> Result<(), ProjectionFailure> {
        self.call("vector", file_path, timeout)
    }

    fn sync_graph(
        &self,
        _root: &Path,
        file_path: &str,
        timeout: Duration,
    ) -> Result<(), ProjectionFailure> {
        self.call("graph", file_path, timeout)
    }
}

#[derive(Default)]
struct RecordingSleeper(Mutex<Vec<Duration>>);

impl Sleeper for RecordingSleeper {
    fn sleep(&self, _ctx: &JobCtx, duration: Duration) -> Result<(), Interrupted> {
        self.0.lock().unwrap().push(duration);
        Ok(())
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

fn limits(failure_threshold: u32) -> BreakerLimits {
    BreakerLimits {
        failure_threshold,
        base_backoff: Duration::from_secs(30),
        max_backoff: Duration::from_secs(900),
    }
}

fn failure(kind: FailureKind) -> Result<(), ProjectionFailure> {
    Err(ProjectionFailure::new(kind, "detail"))
}

fn transient(kind: FailureKind) -> Result<(), ProjectionFailure> {
    Err(ProjectionFailure::new(kind, "daemon could not be reached (timeout)").with_transient_text())
}

fn not_found(file_path: &str) -> Result<(), ProjectionFailure> {
    failure(FailureKind::IndexedFileNotFound {
        project_id: "p1".into(),
        file_path: file_path.into(),
    })
}

struct Harness {
    _dir: TempDir,
    root: PathBuf,
    log: Log,
    store: Arc<FakeStore>,
    projector: Arc<FakeProjector>,
    sleeper: Arc<RecordingSleeper>,
    clock: Clock,
    gateway: SharedBreaker,
    vector: SharedBreaker,
    settings: SyncSettings,
}

impl Harness {
    /// Project p1 with one pending, recorded, on-disk file per `(path, language)`, ids f1...
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let log = Log::default();
        let store = Arc::new(FakeStore {
            log: Arc::clone(&log),
            ..FakeStore::default()
        });
        let mut pending = Vec::new();
        for (index, (path, language)) in files.iter().enumerate() {
            fs::write(root.join(path), "x").unwrap();
            let file = IndexedFile {
                id: format!("f{}", index + 1),
                file_path: path.to_string(),
                language: language.to_string(),
                vectors_synced: false,
                graph_synced: false,
            };
            store
                .records
                .lock()
                .unwrap()
                .insert(path.to_string(), file.clone());
            pending.push(file);
        }
        store.projects.lock().unwrap().push(IndexedProject {
            id: "p1".into(),
            root: Some(root.clone()),
        });
        store.pending.lock().unwrap().insert("p1".into(), pending);
        let projector = Arc::new(FakeProjector {
            log: Arc::clone(&log),
            ..FakeProjector::default()
        });
        let clock = Clock::default();
        let breaker = |name: &str| {
            Arc::new(Mutex::new(SyncCircuitBreaker::with_clock(
                name,
                name,
                name,
                limits(1),
                clock.monotonic(),
            )))
        };
        let gateway = breaker("gateway");
        let vector = breaker("vector");
        Self {
            _dir: dir,
            root,
            log,
            store,
            projector,
            sleeper: Arc::default(),
            clock,
            gateway,
            vector,
            settings: SyncSettings {
                interval: Duration::from_secs(5),
                batch_size: 50,
                concurrency: 1,
                projection_timeout: Duration::from_secs(30),
                embedding_enabled: true,
                graph_enabled: true,
                breaker: limits(1),
            },
        }
    }

    fn worker(&self) -> SyncWorker {
        let projector: Arc<dyn Projector> = self.projector.clone();
        self.worker_with(Some(projector))
    }

    fn worker_with(&self, projector: Option<Arc<dyn Projector>>) -> SyncWorker {
        SyncWorker::new(
            self.store.clone(),
            projector,
            self.sleeper.clone(),
            Arc::clone(&self.gateway),
            Arc::clone(&self.vector),
        )
    }

    fn pass(&self) -> Result<usize, PassError> {
        self.worker()
            .pass(&JobCtx::new(Duration::from_secs(60)), &self.settings)
    }

    fn events(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn has(&self, event: &str) -> bool {
        self.events().iter().any(|seen| seen == event)
    }

    fn calls(&self, kind: &str) -> usize {
        let prefix = format!("{kind} ");
        self.events()
            .iter()
            .filter(|event| event.starts_with(&prefix))
            .count()
    }

    fn slept(&self) -> Vec<Duration> {
        self.sleeper.0.lock().unwrap().clone()
    }

    fn state(breaker: &SharedBreaker) -> BreakerState {
        breaker.lock().unwrap().state()
    }

    /// Open `breaker` (threshold 1) inside its 30 s backoff.
    fn open(breaker: &SharedBreaker) {
        breaker.lock().unwrap().record_failure();
        assert_eq!(Self::state(breaker), BreakerState::Open);
    }

    /// Open `breaker` with its backoff elapsed, so the next arm takes a half-open probe.
    fn open_elapsed(&self, breaker: &SharedBreaker) {
        Self::open(breaker);
        self.clock.advance(Duration::from_secs(30));
        assert!(breaker.lock().unwrap().pending_allowed());
    }

    fn remove_root(root: &Path) {
        for entry in fs::read_dir(root).unwrap() {
            fs::remove_file(entry.unwrap().path()).unwrap();
        }
        fs::remove_dir(root).unwrap();
    }
}

// --- vector retry and classification (sync_worker.py:85-174, :534-603) ---

#[test]
fn vector_transient_failures_retry_after_one_then_two_seconds() {
    let h = Harness::new(&[("a.md", "markdown")]);
    h.projector.script_vector(vec![
        failure(FailureKind::EmbeddingTransport),
        failure(FailureKind::Timeout),
        Ok(()),
    ]);
    assert_eq!(h.pass(), Ok(1));
    assert_eq!(h.calls("vector"), 3);
    assert_eq!(h.slept(), vec![ONE, TWO]);
    assert!(
        h.projector
            .timeouts
            .lock()
            .unwrap()
            .iter()
            .all(|timeout| *timeout == Duration::from_secs(30))
    );
    assert_eq!(Harness::state(&h.vector), BreakerState::Closed);
    assert!(!h.has("requeue_vector f1"));
}

#[test]
fn exhausted_vector_retries_fail_the_vector_breaker_requeue_and_go_on_to_graph() {
    let h = Harness::new(&[("a.py", "python")]);
    h.projector
        .script_vector(vec![failure(FailureKind::Unavailable); 3]);
    assert_eq!(h.pass(), Ok(1), "the graph projection still did work");
    assert_eq!(h.calls("vector"), 3);
    assert_eq!(h.slept(), vec![ONE, TWO]);
    assert_eq!(Harness::state(&h.vector), BreakerState::Open);
    assert_eq!(Harness::state(&h.gateway), BreakerState::Closed);
    assert!(h.has("requeue_vector f1"));
    assert_eq!(h.calls("graph"), 1);
}

#[test]
fn vector_retry_stops_once_an_armed_breaker_opens() {
    let h = Harness::new(&[("a.md", "markdown")]);
    let gateway = Arc::clone(&h.gateway);
    h.projector.hook(move |event| {
        if event.starts_with("vector ") {
            gateway.lock().unwrap().record_failure();
        }
    });
    h.projector
        .script_vector(vec![failure(FailureKind::EmbeddingTransport); 3]);
    h.pass().unwrap();
    assert_eq!(h.calls("vector"), 1);
    assert!(h.slept().is_empty());
    assert!(h.has("requeue_vector f1"));
    assert_eq!(Harness::state(&h.vector), BreakerState::Open);
}

#[test]
fn transient_command_text_retries_then_fails_the_gateway_breaker() {
    let h = Harness::new(&[("a.py", "python")]);
    h.projector
        .script_vector(vec![transient(FailureKind::Command); 3]);
    assert_eq!(h.pass(), Ok(0));
    assert_eq!(h.slept(), vec![ONE, TWO]);
    assert_eq!(Harness::state(&h.gateway), BreakerState::Open);
    assert_eq!(Harness::state(&h.vector), BreakerState::Closed);
    assert!(h.has("requeue_vector f1"));
    assert_eq!(
        h.calls("graph"),
        0,
        "an open gateway breaker arms no graph sync"
    );
    assert!(!h.has("mark_graph_attempted f1"));
}

#[test]
fn config_unavailable_fails_the_gateway_requeues_and_skips_graph() {
    let h = Harness::new(&[("a.py", "python")]);
    h.projector
        .script_vector(vec![transient(FailureKind::ConfigUnavailable); 3]);
    assert_eq!(h.pass(), Ok(0));
    assert_eq!(h.calls("vector"), 3, "timeout text makes it transient");
    assert_eq!(h.slept(), vec![ONE, TWO]);
    assert_eq!(Harness::state(&h.gateway), BreakerState::Open);
    assert!(h.has("requeue_vector f1"));
    assert_eq!(h.calls("graph"), 0);

    let h = Harness::new(&[("a.py", "python")]);
    h.gateway.lock().unwrap().apply_limits(limits(5));
    h.projector
        .script_vector(vec![failure(FailureKind::ConfigUnavailable)]);
    assert_eq!(h.pass(), Ok(0));
    assert_eq!(
        h.calls("vector"),
        1,
        "without timeout text it is not retried"
    );
    assert!(h.slept().is_empty());
    assert!(h.has("requeue_vector f1"));
    assert_eq!(h.calls("graph"), 0, "the file returns before graph sync");
}

#[test]
fn non_transient_vector_failures_are_not_retried_and_count_as_success() {
    for kind in [FailureKind::Command, FailureKind::FalkorTransport] {
        let h = Harness::new(&[("a.py", "python")]);
        h.projector.script_vector(vec![failure(kind.clone())]);
        assert_eq!(h.pass(), Ok(1), "{kind:?}: graph still did work");
        assert_eq!(h.calls("vector"), 1, "{kind:?}");
        assert!(h.slept().is_empty(), "{kind:?}");
        assert_eq!(Harness::state(&h.vector), BreakerState::Closed, "{kind:?}");
        assert_eq!(Harness::state(&h.gateway), BreakerState::Closed, "{kind:?}");
        assert!(!h.has("requeue_vector f1"), "{kind:?}");
        assert_eq!(h.calls("graph"), 1, "{kind:?}");
    }
}

#[test]
fn busy_releases_the_vector_probe_as_inconclusive_and_goes_on_to_graph() {
    let h = Harness::new(&[("a.py", "python")]);
    h.open_elapsed(&h.vector);
    h.projector.script_vector(vec![failure(FailureKind::Busy)]);
    assert_eq!(h.pass(), Ok(1));
    assert_eq!(h.calls("vector"), 1);
    assert_eq!(
        Harness::state(&h.vector),
        BreakerState::Open,
        "an inconclusive probe reopens"
    );
    assert_eq!(Harness::state(&h.gateway), BreakerState::Closed);
    assert!(!h.has("requeue_vector f1"));
    assert_eq!(h.calls("graph"), 1);
}

#[test]
fn vector_marks_the_attempt_first_and_a_failed_mark_counts_as_success() {
    let h = Harness::new(&[("a.md", "markdown")]);
    assert_eq!(h.pass(), Ok(1));
    let events = h.events();
    let mark = events.iter().position(|e| e == "mark_vector_attempted f1");
    let project = events.iter().position(|e| e == "vector a.md");
    assert!(mark.is_some() && mark < project, "{events:?}");

    let h = Harness::new(&[("a.md", "markdown")]);
    h.open_elapsed(&h.vector);
    h.store.fail_on("mark_vector_attempted f1");
    assert_eq!(h.pass(), Ok(1), "the graph mark still did work");
    assert_eq!(h.calls("vector"), 0);
    assert_eq!(
        Harness::state(&h.vector),
        BreakerState::Closed,
        "the probe is recorded as a success"
    );
    assert!(h.has("mark_graph_synced f1"));
}

// --- missing files and projects (sync_worker.py:217-283, :487-498) ---

#[test]
fn a_vanished_record_or_missing_source_is_skipped_without_projection() {
    let h = Harness::new(&[("a.py", "python")]);
    h.store.forget("a.py");
    assert_eq!(h.pass(), Ok(0));
    assert!(h.has("get_file a.py"));
    assert_eq!(h.calls("vector") + h.calls("graph"), 0);

    let h = Harness::new(&[("a.py", "python")]);
    fs::remove_file(h.root.join("a.py")).unwrap();
    assert_eq!(h.pass(), Ok(0));
    assert!(h.has("get_file a.py"));
    assert_eq!(h.calls("vector") + h.calls("graph"), 0);
}

#[test]
fn indexed_file_not_found_with_the_file_present_goes_on_to_graph() {
    let h = Harness::new(&[("a.py", "python")]);
    h.projector.script_vector(vec![not_found("a.py")]);
    assert_eq!(h.pass(), Ok(1));
    assert_eq!(h.calls("graph"), 1);
    assert!(!h.has("requeue_vector f1"));
    assert!(!h.has("purge p1"));
    assert_eq!(
        h.events().iter().filter(|e| *e == "get_file a.py").count(),
        2,
        "the handler re-reads the record"
    );
}

#[test]
fn indexed_file_not_found_with_the_record_gone_returns_false() {
    let h = Harness::new(&[("a.py", "python")]);
    let store = Arc::clone(&h.store);
    h.projector.hook(move |_| store.forget("a.py"));
    h.projector.script_vector(vec![not_found("a.py")]);
    assert_eq!(h.pass(), Ok(0));
    assert_eq!(h.calls("vector"), 1);
    assert_eq!(h.calls("graph"), 0);
    assert!(!h.has("purge p1"));
}

#[test]
fn indexed_file_not_found_with_the_root_gone_purges_the_project() {
    let h = Harness::new(&[("a.py", "python")]);
    let root = h.root.clone();
    h.projector.hook(move |_| Harness::remove_root(&root));
    h.projector.script_vector(vec![not_found("a.py")]);
    assert_eq!(h.pass(), Ok(0));
    assert!(h.has("purge p1"));
    assert_eq!(h.calls("graph"), 0);
}

#[test]
fn indexed_file_not_found_with_the_source_gone_returns_false() {
    let h = Harness::new(&[("a.py", "python")]);
    let path = h.root.join("a.py");
    h.projector.hook(move |_| fs::remove_file(&path).unwrap());
    h.projector.script_vector(vec![not_found("a.py")]);
    assert_eq!(h.pass(), Ok(0));
    assert_eq!(h.calls("vector"), 1);
    assert_eq!(h.calls("graph"), 0);
    assert!(!h.has("purge p1"));
}

#[test]
fn project_not_found_purges_only_when_the_root_is_gone() {
    let h = Harness::new(&[("a.py", "python")]);
    h.projector
        .script_vector(vec![failure(FailureKind::ProjectNotFound)]);
    assert_eq!(h.pass(), Ok(0));
    assert_eq!(h.calls("vector"), 1);
    assert_eq!(h.calls("graph"), 0);
    assert!(!h.has("purge p1"));
    assert_eq!(Harness::state(&h.vector), BreakerState::Closed);

    let h = Harness::new(&[("a.py", "python")]);
    let root = h.root.clone();
    h.projector.hook(move |_| Harness::remove_root(&root));
    h.projector
        .script_vector(vec![failure(FailureKind::ProjectNotFound)]);
    assert_eq!(h.pass(), Ok(0));
    assert!(h.has("purge p1"));
}

#[cfg(unix)]
#[test]
fn a_permission_error_on_the_root_never_purges() {
    use std::os::unix::fs::PermissionsExt;
    let h = Harness::new(&[("a.py", "python")]);
    let parent = h.root.parent().unwrap().to_path_buf();
    let locked = parent.clone();
    h.projector.hook(move |_| {
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    });
    h.projector.script_vector(vec![not_found("a.py")]);
    let outcome = h.pass();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(outcome, Ok(0));
    assert!(!h.has("purge p1"));
    assert_eq!(h.calls("graph"), 0, "the stat error escapes the file");
}

// --- graph sync (sync_worker.py:51-82, :120-145, :605-702) ---

#[test]
fn non_graph_languages_are_marked_graph_synced_even_with_the_gateway_open() {
    let h = Harness::new(&[("a.md", "markdown")]);
    Harness::open(&h.gateway);
    assert_eq!(h.pass(), Ok(1));
    assert!(h.has("pending_files p1 50 false true"), "{:?}", h.events());
    assert_eq!(h.calls("vector"), 0);
    assert_eq!(h.calls("graph"), 0);
    assert!(h.has("mark_graph_synced f1"));
}

#[test]
fn graph_transport_failures_retry_then_requeue_and_count_as_breaker_success() {
    for kind in [
        FailureKind::FalkorTransport,
        FailureKind::Timeout,
        FailureKind::Unavailable,
    ] {
        let h = Harness::new(&[("a.py", "python")]);
        h.projector.script_graph(vec![failure(kind.clone()); 3]);
        let mut settings = h.settings.clone();
        settings.embedding_enabled = false;
        let outcome = h
            .worker()
            .pass(&JobCtx::new(Duration::from_secs(60)), &settings);
        assert_eq!(outcome, Ok(0), "{kind:?}");
        assert_eq!(h.calls("graph"), 3, "{kind:?}");
        assert_eq!(h.slept(), vec![ONE, TWO], "{kind:?}");
        assert!(h.has("mark_graph_attempted f1"), "{kind:?}");
        assert!(h.has("requeue_graph f1"), "{kind:?}");
        assert_eq!(Harness::state(&h.gateway), BreakerState::Closed, "{kind:?}");
    }
}

#[test]
fn graph_does_not_retry_embedding_transport_or_transient_text() {
    for result in [
        failure(FailureKind::EmbeddingTransport),
        transient(FailureKind::Command),
    ] {
        let h = Harness::new(&[("a.py", "python")]);
        h.projector.script_graph(vec![result.clone()]);
        assert_eq!(h.pass(), Ok(1), "{result:?}: the vector did work");
        assert_eq!(h.calls("graph"), 1, "{result:?}");
        assert!(h.slept().is_empty(), "{result:?}");
        assert!(!h.has("requeue_graph f1"), "{result:?}");
        assert_eq!(
            Harness::state(&h.gateway),
            BreakerState::Closed,
            "{result:?}"
        );
    }
}

#[test]
fn graph_config_unavailable_fails_the_gateway_and_keeps_the_vector_result() {
    let h = Harness::new(&[("a.py", "python")]);
    h.projector
        .script_graph(vec![failure(FailureKind::ConfigUnavailable)]);
    assert_eq!(h.pass(), Ok(1));
    assert_eq!(h.calls("graph"), 1);
    assert!(h.has("requeue_graph f1"));
    assert_eq!(Harness::state(&h.gateway), BreakerState::Open);
}

#[test]
fn store_errors_follow_the_python_call_site() {
    // A graph-path store error is logged and keeps the vector result.
    let h = Harness::new(&[("a.md", "markdown")]);
    h.store.fail_on("mark_graph_synced f1");
    assert_eq!(h.pass(), Ok(1));

    // A failed vector requeue escapes the file: graph is skipped, the pass goes on.
    let h = Harness::new(&[("a.py", "python"), ("b.md", "markdown")]);
    h.projector
        .script_vector(vec![failure(FailureKind::Unavailable); 3]);
    h.store.fail_on("requeue_vector f1");
    assert_eq!(h.pass(), Ok(1), "only b.md did work");
    assert!(!h.has("graph a.py"));
    assert!(h.has("mark_graph_synced f2"));

    // A failed record read counts that file as not synced.
    let h = Harness::new(&[("a.md", "markdown"), ("b.md", "markdown")]);
    h.store.fail_on("get_file a.md");
    assert_eq!(h.pass(), Ok(1));
    assert!(h.has("vector b.md"));
}

// --- the pass (sync_worker.py:375-484, :705-753) ---

#[test]
fn pins_sync_first_and_a_pin_failure_fails_its_breaker() {
    let h = Harness::new(&[("a.py", "python")]);
    let pin = IndexedFile {
        id: "pin1".into(),
        file_path: "pin.py".into(),
        language: "python".into(),
        vectors_synced: false,
        graph_synced: false,
    };
    h.store.pins.lock().unwrap().insert(
        "p1".into(),
        vec![PinnedFile {
            file: pin,
            vectors: true,
            graph: true,
        }],
    );
    h.projector
        .script_vector(vec![failure(FailureKind::Command)]);
    assert_eq!(h.pass(), Ok(1));
    let events = h.events();
    assert_eq!(
        events[..5],
        [
            "list_projects",
            "pending_files p1 50 true true",
            "pending_pins p1 50 true true",
            "vector pin.py",
            "graph pin.py",
        ],
        "{events:?}"
    );
    assert_eq!(
        Harness::state(&h.vector),
        BreakerState::Open,
        "any pin failure counts against its breaker"
    );
    assert!(
        !h.has("vector a.py"),
        "the open vector breaker arms no file"
    );
    assert!(h.has("graph a.py"));
}

#[test]
fn without_a_projector_nothing_is_projected_and_pins_are_not_read() {
    let h = Harness::new(&[("a.py", "python")]);
    let outcome = h
        .worker_with(None)
        .pass(&JobCtx::new(Duration::from_secs(60)), &h.settings);
    assert_eq!(outcome, Ok(0));
    assert!(h.has("pending_files p1 50 false true"), "{:?}", h.events());
    assert!(!h.events().iter().any(|e| e.starts_with("pending_pins")));
    assert!(!h.has("mark_vector_attempted f1"));
    assert!(!h.has("mark_graph_synced f1"));
}

#[test]
fn projects_without_a_usable_root_are_skipped_and_the_rest_read_the_batch() {
    let mut h = Harness::new(&[("a.md", "markdown")]);
    let missing = h.root.join("missing");
    let mut projects = h.store.projects.lock().unwrap();
    projects.insert(
        0,
        IndexedProject {
            id: "p0".into(),
            root: None,
        },
    );
    projects.insert(
        1,
        IndexedProject {
            id: "p9".into(),
            root: Some(missing),
        },
    );
    drop(projects);
    h.settings.batch_size = 7;
    h.settings.graph_enabled = false;
    assert_eq!(h.pass(), Ok(1));
    let reads: Vec<String> = h
        .events()
        .into_iter()
        .filter(|e| e.starts_with("pending_"))
        .collect();
    assert_eq!(
        reads,
        [
            "pending_files p1 7 true false",
            "pending_pins p1 7 true false"
        ]
    );
}

#[test]
fn files_run_concurrently_up_to_the_limit_when_breakers_are_closed() {
    let mut h = Harness::new(&[
        ("a.md", "markdown"),
        ("b.md", "markdown"),
        ("c.md", "markdown"),
    ]);
    h.settings.concurrency = 3;
    h.projector.hold_for.store(3, Ordering::SeqCst);
    assert_eq!(h.pass(), Ok(3));
    assert_eq!(h.projector.max_in_flight.load(Ordering::SeqCst), 3);
    assert_eq!(h.calls("vector"), 3);
}

#[test]
fn an_open_breaker_probes_one_file_at_a_time_and_a_failed_probe_holds_the_rest() {
    let mut h = Harness::new(&[
        ("a.md", "markdown"),
        ("b.md", "markdown"),
        ("c.md", "markdown"),
    ]);
    h.settings.concurrency = 3;
    h.settings.graph_enabled = false;
    h.projector.hold_for.store(3, Ordering::SeqCst);
    h.open_elapsed(&h.vector);
    h.projector
        .script_vector(vec![failure(FailureKind::EmbeddingTransport); 3]);
    assert_eq!(h.pass(), Ok(0));
    assert_eq!(h.projector.max_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(h.calls("vector"), 3, "all three attempts are the probe's");
    assert!(h.has("vector a.md"));
    assert!(!h.has("vector b.md") && !h.has("vector c.md"));
    assert_eq!(Harness::state(&h.vector), BreakerState::Open);
}

#[test]
fn a_successful_probe_releases_the_rest_concurrently() {
    let mut h = Harness::new(&[
        ("a.md", "markdown"),
        ("b.md", "markdown"),
        ("c.md", "markdown"),
    ]);
    h.settings.concurrency = 3;
    h.settings.graph_enabled = false;
    h.open_elapsed(&h.vector);
    assert_eq!(h.pass(), Ok(3));
    let first = h.events().into_iter().find(|e| e.starts_with("vector "));
    assert_eq!(
        first.as_deref(),
        Some("vector a.md"),
        "the probe goes first"
    );
    assert_eq!(h.calls("vector"), 3);
    assert_eq!(Harness::state(&h.vector), BreakerState::Closed);
}

#[test]
fn each_pass_applies_the_latest_vector_breaker_limits() {
    let mut h = Harness::new(&[("a.md", "markdown")]);
    h.settings.breaker = limits(3);
    h.projector
        .script_vector(vec![failure(FailureKind::Unavailable); 3]);
    h.pass().unwrap();
    assert!(h.has("requeue_vector f1"));
    assert_eq!(
        Harness::state(&h.vector),
        BreakerState::Closed,
        "one failure is under the threshold of 3"
    );
}

#[test]
fn a_pass_stops_at_a_cancelled_context() {
    let h = Harness::new(&[("a.md", "markdown")]);
    let ctx = JobCtx::new(Duration::from_secs(60));
    ctx.cancel();
    assert_eq!(
        h.worker().pass(&ctx, &h.settings),
        Err(PassError::Interrupted(Interrupted::Stopped))
    );
    assert_eq!(h.calls("vector") + h.calls("graph"), 0);
}

// --- the driver step (sync_worker.py:286-372) ---

#[test]
fn step_waits_for_startup_then_reports_the_pass_with_the_interval() {
    let h = Harness::new(&[("a.md", "markdown")]);
    let ctx = JobCtx::new(Duration::from_secs(60));
    let waiting = h.worker().step(&ctx, &h.settings, false);
    assert!(waiting.ok);
    assert_eq!(waiting.error, None);
    assert_eq!(waiting.next_delay, Some(Duration::from_secs(5)));
    assert!(h.events().is_empty(), "no pass before startup is ready");

    let ran = h.worker().step(&ctx, &h.settings, true);
    assert!(ran.ok);
    assert_eq!(ran.count, Some(1));
    assert_eq!(ran.next_delay, Some(Duration::from_secs(5)));
}

#[test]
fn step_skips_quietly_while_the_hub_is_down_and_reports_other_failures() {
    let h = Harness::new(&[("a.md", "markdown")]);
    h.store.pool_down.store(true, Ordering::SeqCst);
    let ctx = JobCtx::new(Duration::from_secs(60));
    assert_eq!(
        h.worker().pass(&ctx, &h.settings),
        Err(PassError::Store(StoreError::PoolUnavailable(
            "hub pool unavailable".into()
        )))
    );
    let skipped = h.worker().step(&ctx, &h.settings, true);
    assert!(skipped.ok);
    assert_eq!(skipped.error, None);
    assert_eq!(skipped.next_delay, Some(Duration::from_secs(5)));

    let h = Harness::new(&[("a.md", "markdown")]);
    h.store.fail_on("list_projects");
    let failed = h.worker().step(&ctx, &h.settings, true);
    assert!(!failed.ok);
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("list_projects failed")),
        "{:?}",
        failed.error
    );
    assert_eq!(failed.next_delay, Some(Duration::from_secs(5)));
}

#[test]
fn thread_sleeper_waits_and_ends_early_when_stopped() {
    let ctx = JobCtx::new(Duration::from_secs(60));
    let start = Instant::now();
    assert_eq!(ThreadSleeper.sleep(&ctx, Duration::from_millis(20)), Ok(()));
    assert!(start.elapsed() >= Duration::from_millis(20));

    ctx.cancel();
    let start = Instant::now();
    assert_eq!(
        ThreadSleeper.sleep(&ctx, Duration::from_secs(60)),
        Err(Interrupted::Stopped)
    );
    assert!(start.elapsed() < Duration::from_secs(1));
}
