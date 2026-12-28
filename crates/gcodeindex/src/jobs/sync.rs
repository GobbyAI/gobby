//! The code-index sync worker: the port of src/gobby/code_index/sync_worker.py. Each pass
//! projects pending indexed files and moved overlay pins into the vector and graph
//! projections, retrying transient failures and gating each store behind its breaker.
//! The periodic driver owns the cadence: `step` runs one pass and asks for the interval as
//! its next delay. [`super::native`] registers it, dormant until the family's cut is active.
//!
//! Named difference: Python classified projection failures by exception class plus stderr
//! text (sync_worker.py:44-47, :85-102); here the projector reports a typed
//! [`ProjectionFailure`], and the adapter owns the classification.

use std::collections::VecDeque;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gobby_core::periodic::NativeOutcome;

use super::breaker::{BreakerLimits, BreakerState, SyncCircuitBreaker};
use super::{Interrupted, JobCtx};

/// The waits between the three attempts of a transient projection failure.
pub const RETRY_BACKOFF: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];

/// Languages whose files get graph projection; the rest are marked graph-synced directly.
pub const GRAPH_SYNC_LANGUAGES: [&str; 17] = [
    "c",
    "cpp",
    "csharp",
    "dart",
    "elixir",
    "go",
    "java",
    "javascript",
    "javascriptreact",
    "jsx",
    "php",
    "python",
    "ruby",
    "rust",
    "tsx",
    "typescript",
    "typescriptreact",
];

/// An indexed project; `root` is already expanded, `None` when the project has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedProject {
    pub id: String,
    pub root: Option<PathBuf>,
}

/// The part of an indexed file row the worker reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedFile {
    pub id: String,
    pub file_path: String,
    pub language: String,
    pub vectors_synced: bool,
    pub graph_synced: bool,
}

/// A moved overlay pin awaiting projection in its own namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedFile {
    pub file: IndexedFile,
    pub vectors: bool,
    pub graph: bool,
}

/// Which pending work one pass reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingQuery {
    pub limit: usize,
    pub vectors: bool,
    pub graph: bool,
}

/// What kind of projection failure the adapter saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureKind {
    /// Daemon-served effective configuration was unreachable.
    ConfigUnavailable,
    /// Every requested file lock was contended.
    Busy,
    /// The projection index has no such file for the project.
    IndexedFileNotFound {
        project_id: String,
        file_path: String,
    },
    /// The projection index has no project for the root.
    ProjectNotFound,
    /// The embedding endpoint was unreachable.
    EmbeddingTransport,
    /// Graph store I/O timed out or would block.
    FalkorTransport,
    /// The projection exceeded its timeout.
    Timeout,
    /// The projection could not run at all.
    Unavailable,
    /// Any other failure, a degraded projection result included.
    Command,
}

impl FailureKind {
    pub(super) const fn log_label(&self) -> &'static str {
        match self {
            Self::ConfigUnavailable => "configuration unavailable",
            Self::Busy => "index lock busy",
            Self::IndexedFileNotFound { .. } => "indexed file missing",
            Self::ProjectNotFound => "project missing",
            Self::EmbeddingTransport => "embedding transport unavailable",
            Self::FalkorTransport => "graph transport unavailable",
            Self::Timeout => "operation timed out",
            Self::Unavailable => "projection unavailable",
            Self::Command => "projection failed",
        }
    }
}

/// One failed projection. `transient_text` is set when the failure's text names a hub
/// handshake or daemon reachability timeout; vector sync retries such a failure whatever
/// its kind, except `Timeout` and `Unavailable`, which are always retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionFailure {
    pub kind: FailureKind,
    pub transient_text: bool,
    /// Text for logs and reports. Never a credential, connection string, or URL with
    /// userinfo or a query: the adapter redacts before it fills this.
    pub detail: String,
}

impl ProjectionFailure {
    pub fn new(kind: FailureKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            transient_text: false,
            detail: detail.into(),
        }
    }

    pub fn with_transient_text(mut self) -> Self {
        self.transient_text = true;
        self
    }
}

impl fmt::Display for ProjectionFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.detail)
    }
}

/// A store call's failure; a pass that meets `PoolUnavailable` is skipped quietly. The
/// detail is logged and reported verbatim, so it is never a credential or connection
/// string: the adapter redacts pool errors before it fills it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    PoolUnavailable(String),
    Other(String),
}

impl StoreError {
    pub(super) const fn log_label(&self) -> &'static str {
        match self {
            Self::PoolUnavailable(_) => "hub unavailable",
            Self::Other(_) => "store operation failed",
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PoolUnavailable(detail) | Self::Other(detail) => f.write_str(detail),
        }
    }
}

/// Why a pass ended early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassError {
    Store(StoreError),
    Interrupted(Interrupted),
}

/// The index rows the worker reads and stamps.
pub trait SyncStore: Send + Sync {
    fn list_projects(&self) -> Result<Vec<IndexedProject>, StoreError>;
    fn pending_files(
        &self,
        project_id: &str,
        query: PendingQuery,
    ) -> Result<Vec<IndexedFile>, StoreError>;
    fn pending_pins(
        &self,
        project_id: &str,
        query: PendingQuery,
    ) -> Result<Vec<PinnedFile>, StoreError>;
    fn get_file(
        &self,
        project_id: &str,
        file_path: &str,
    ) -> Result<Option<IndexedFile>, StoreError>;
    fn mark_vector_attempted(&self, file_id: &str) -> Result<(), StoreError>;
    fn mark_graph_attempted(&self, file_id: &str) -> Result<(), StoreError>;
    fn requeue_vector(&self, file_id: &str) -> Result<(), StoreError>;
    fn requeue_graph(&self, file_id: &str) -> Result<(), StoreError>;
    fn mark_graph_synced(&self, file: &IndexedFile) -> Result<(), StoreError>;
    fn purge_missing_project(&self, project_id: &str, root: &Path) -> Result<(), StoreError>;
}

/// Projects one file into a store. A skipped projection is `Ok`.
pub trait Projector: Send + Sync {
    fn sync_vector(
        &self,
        root: &Path,
        file_path: &str,
        timeout: Duration,
    ) -> Result<(), ProjectionFailure>;
    fn sync_graph(
        &self,
        root: &Path,
        file_path: &str,
        timeout: Duration,
    ) -> Result<(), ProjectionFailure>;
}

/// Waits out a retry backoff, ending early when the run stops.
pub trait Sleeper: Send + Sync {
    fn sleep(&self, ctx: &JobCtx, duration: Duration) -> Result<(), Interrupted>;
}

/// The production sleeper: sleeps the calling thread in short slices, checking the run's
/// context between them.
#[derive(Debug, Clone, Copy, Default)]
pub struct ThreadSleeper;

const SLEEP_SLICE: Duration = Duration::from_millis(50);

impl Sleeper for ThreadSleeper {
    fn sleep(&self, ctx: &JobCtx, duration: Duration) -> Result<(), Interrupted> {
        let start = Instant::now();
        loop {
            ctx.checkpoint()?;
            let left = duration.saturating_sub(start.elapsed());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(SLEEP_SLICE));
        }
    }
}

/// The settings each pass reads afresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSettings {
    pub interval: Duration,
    pub batch_size: usize,
    pub concurrency: usize,
    pub projection_timeout: Duration,
    pub embedding_enabled: bool,
    pub graph_enabled: bool,
    /// Applied to the vector breaker at the start of every pass.
    pub breaker: BreakerLimits,
}

/// A breaker the worker's threads share.
pub type SharedBreaker = Arc<Mutex<SyncCircuitBreaker>>;

/// The vector sync breaker, named as Python names it.
pub fn vector_breaker(limits: BreakerLimits) -> SyncCircuitBreaker {
    SyncCircuitBreaker::new("Vector sync", "embedding endpoint", "vector sync", limits)
}

/// How often the hub-unavailable warning may repeat (Python's `ThrottledLogger` default).
const POOL_WARNING_INTERVAL: Duration = Duration::from_secs(60);

/// The long-lived worker. The gateway breaker is shared with the rest of the daemon; the
/// vector breaker belongs to this worker and outlives each pass.
pub struct SyncWorker {
    store: Arc<dyn SyncStore>,
    projector: Option<Arc<dyn Projector>>,
    sleeper: Arc<dyn Sleeper>,
    gateway: SharedBreaker,
    vector: SharedBreaker,
    pool_warned_at: Mutex<Option<Instant>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Which {
    Gateway,
    Vector,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Store {
    Vector,
    Graph,
}

impl Store {
    fn name(self) -> &'static str {
        match self {
            Self::Vector => "vector",
            Self::Graph => "graph",
        }
    }

    /// Python's `_is_transient_vector_error` / `_is_transient_graph_error` (:85-102).
    fn retries(self, failure: &ProjectionFailure) -> bool {
        match self {
            Self::Vector => match failure.kind {
                FailureKind::EmbeddingTransport
                | FailureKind::Timeout
                | FailureKind::Unavailable => true,
                _ => failure.transient_text,
            },
            Self::Graph => matches!(
                failure.kind,
                FailureKind::FalkorTransport | FailureKind::Timeout | FailureKind::Unavailable
            ),
        }
    }
}

/// A file's sync ended early with an error Python let escape the file.
type Escape = String;

fn lock(breaker: &SharedBreaker) -> MutexGuard<'_, SyncCircuitBreaker> {
    breaker.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `Path.is_dir`: false for a missing path or a non-directory parent, an error otherwise
/// (a permission error never reads as missing, so it never purges).
fn is_dir(path: &Path) -> Result<bool, Escape> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(error) if is_missing(&error) => Ok(false),
        Err(error) => Err(format!("cannot stat {}: {error}", path.display())),
    }
}

/// `Path.exists`, with the same error rule as [`is_dir`].
fn exists(path: &Path) -> Result<bool, Escape> {
    match std::fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if is_missing(&error) => Ok(false),
        Err(error) => Err(format!("cannot stat {}: {error}", path.display())),
    }
}

fn is_missing(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

fn needs_graph(file: &IndexedFile) -> bool {
    GRAPH_SYNC_LANGUAGES.contains(&file.language.to_lowercase().as_str())
}

impl SyncWorker {
    pub fn new(
        store: Arc<dyn SyncStore>,
        projector: Option<Arc<dyn Projector>>,
        sleeper: Arc<dyn Sleeper>,
        gateway: SharedBreaker,
        vector: SharedBreaker,
    ) -> Self {
        Self {
            store,
            projector,
            sleeper,
            gateway,
            vector,
            pool_warned_at: Mutex::new(None),
        }
    }

    /// One pass over every indexed project (sync_worker.py:375-484); returns how many
    /// files did work.
    pub fn pass(&self, ctx: &JobCtx, settings: &SyncSettings) -> Result<usize, PassError> {
        ctx.checkpoint().map_err(PassError::Interrupted)?;
        lock(&self.vector).apply_limits(settings.breaker);
        let projects = self.store.list_projects().map_err(PassError::Store)?;
        let concurrency = settings.concurrency.max(1);
        let vectors_wanted = settings.embedding_enabled
            && self.projector.is_some()
            && lock(&self.vector).pending_allowed()
            && lock(&self.gateway).pending_allowed();
        let query = PendingQuery {
            limit: settings.batch_size,
            vectors: vectors_wanted,
            graph: settings.graph_enabled,
        };
        let mut relevant = Vec::new();
        if self.projector.is_some() {
            relevant.push(Which::Gateway);
        }
        if vectors_wanted {
            relevant.push(Which::Vector);
        }

        let mut total = 0;
        for project in projects {
            ctx.checkpoint().map_err(PassError::Interrupted)?;
            let Some(root) = project.root.filter(|root| !root.as_os_str().is_empty()) else {
                continue;
            };
            match is_dir(&root) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => {
                    tracing::warn!(
                        "Sync worker: skipping project {}: unable to inspect checkout root",
                        project.id
                    );
                    continue;
                }
            }
            let files = self
                .store
                .pending_files(&project.id, query)
                .map_err(PassError::Store)?;
            if self.projector.is_some() {
                let pins = self
                    .store
                    .pending_pins(&project.id, query)
                    .map_err(PassError::Store)?;
                for pin in &pins {
                    ctx.checkpoint().map_err(PassError::Interrupted)?;
                    self.sync_pin(ctx, settings, &root, pin);
                }
            }
            if files.is_empty() {
                continue;
            }
            let file_count = files.len();
            let mut pending: VecDeque<IndexedFile> = files.into();
            let mut synced = 0;
            while !pending.is_empty() && self.any_in(&relevant, BreakerState::Open) {
                ctx.checkpoint().map_err(PassError::Interrupted)?;
                if let Some(file) = pending.pop_front()
                    && self.sync_pending(ctx, settings, &project.id, &root, &file)
                {
                    synced += 1;
                }
            }
            if !pending.is_empty()
                && relevant
                    .iter()
                    .all(|which| lock(self.breaker(*which)).state() == BreakerState::Closed)
            {
                synced +=
                    self.sync_concurrently(ctx, settings, &project.id, &root, pending, concurrency);
                ctx.checkpoint().map_err(PassError::Interrupted)?;
            }
            if synced > 0 {
                log::debug!(
                    "Sync worker: processed {synced}/{file_count} files for project {}",
                    project.id
                );
            }
            total += synced;
        }
        Ok(total)
    }

    /// One driver step (sync_worker.py:286-372): a pass once startup is ready, with the
    /// interval as the next delay. A hub outage skips the pass with a throttled warning.
    pub fn step(
        &self,
        ctx: &JobCtx,
        settings: &SyncSettings,
        startup_ready: bool,
    ) -> NativeOutcome {
        let outcome = |ok: bool, error: Option<String>, count: Option<u64>| NativeOutcome {
            ok,
            error,
            next_delay: Some(settings.interval),
            count,
        };
        if !startup_ready {
            return outcome(true, None, None);
        }
        match self.pass(ctx, settings) {
            Ok(count) => outcome(true, None, Some(count as u64)),
            Err(PassError::Store(StoreError::PoolUnavailable(_))) => {
                self.warn_pool_unavailable();
                outcome(true, None, None)
            }
            Err(PassError::Store(error)) => {
                tracing::error!("Sync worker pass error: {}", error.log_label());
                outcome(
                    false,
                    Some(format!("Sync worker pass error: {error}")),
                    None,
                )
            }
            Err(PassError::Interrupted(interrupted)) => outcome(
                false,
                Some(format!("Sync worker pass interrupted: {interrupted:?}")),
                None,
            ),
        }
    }

    /// Reports a skipped pass at most once per [`POOL_WARNING_INTERVAL`].
    pub(super) fn warn_pool_unavailable(&self) {
        let mut warned_at = self
            .pool_warned_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if warned_at.is_none_or(|at| at.elapsed() >= POOL_WARNING_INTERVAL) {
            *warned_at = Some(Instant::now());
            tracing::warn!("Sync worker: hub temporarily unavailable; skipping pass");
        }
    }

    fn breaker(&self, which: Which) -> &SharedBreaker {
        match which {
            Which::Gateway => &self.gateway,
            Which::Vector => &self.vector,
        }
    }

    fn any_in(&self, breakers: &[Which], state: BreakerState) -> bool {
        breakers
            .iter()
            .any(|which| lock(self.breaker(*which)).state() == state)
    }

    /// `_arm_breakers` (:177-189). The guards are taken in a fixed order and held across
    /// the check and the arm, so no other worker takes the probe in between.
    fn arm(&self, breakers: &[Which]) -> Option<Vec<Which>> {
        let mut guards: Vec<_> = breakers
            .iter()
            .map(|which| lock(self.breaker(*which)))
            .collect();
        if guards.iter().any(|guard| !guard.pending_allowed()) {
            return None;
        }
        for guard in &mut guards {
            guard.should_attempt();
        }
        Some(breakers.to_vec())
    }

    /// `_record_breaker_outcomes` (:192-203): failed, then inconclusive, else success.
    fn record(&self, armed: &[Which], failed: &[Which], inconclusive: &[Which]) {
        for which in armed {
            let mut breaker = lock(self.breaker(*which));
            if failed.contains(which) {
                breaker.record_failure();
            } else if inconclusive.contains(which) {
                breaker.record_inconclusive();
            } else {
                breaker.record_success();
            }
        }
    }

    /// `_sync_*_file_with_retry` (:105-174): three attempts, 1 s then 2 s apart, ending
    /// early once a guarding breaker is OPEN. Non-transient failures return at once.
    fn project(
        &self,
        ctx: &JobCtx,
        store: Store,
        root: &Path,
        file_path: &str,
        timeout: Duration,
        guards: &[Which],
    ) -> Result<(), ProjectionFailure> {
        let Some(projector) = self.projector.as_deref() else {
            return Ok(());
        };
        let mut attempt = 0;
        loop {
            let result = match store {
                Store::Vector => projector.sync_vector(root, file_path, timeout),
                Store::Graph => projector.sync_graph(root, file_path, timeout),
            };
            let Err(failure) = result else {
                return Ok(());
            };
            if !store.retries(&failure) {
                return Err(failure);
            }
            if attempt == 0 {
                tracing::warn!(
                    "Sync worker: transient {} sync failure; retrying up to {} times: {}",
                    store.name(),
                    RETRY_BACKOFF.len(),
                    failure.kind.log_label()
                );
            }
            if attempt == RETRY_BACKOFF.len() || self.any_in(guards, BreakerState::Open) {
                return Err(failure);
            }
            if self.sleeper.sleep(ctx, RETRY_BACKOFF[attempt]).is_err() {
                return Err(failure);
            }
            attempt += 1;
        }
    }

    /// `_sync_pinned_file` (:705-753): any failure counts against its breaker.
    fn sync_pin(&self, ctx: &JobCtx, settings: &SyncSettings, root: &Path, pin: &PinnedFile) {
        let path = &pin.file.file_path;
        let timeout = settings.projection_timeout;
        if pin.vectors {
            let guards = [Which::Gateway, Which::Vector];
            if let Some(armed) = self.arm(&guards) {
                match self.project(ctx, Store::Vector, root, path, timeout, &guards) {
                    Ok(()) => self.record(&armed, &[], &[]),
                    Err(failure) => {
                        self.record(&armed, &[Which::Vector], &[]);
                        tracing::error!(
                            "Sync worker: pinned vector sync failed: {}",
                            failure.kind.log_label()
                        );
                    }
                }
            }
        }
        if pin.graph {
            let guards = [Which::Gateway];
            if let Some(armed) = self.arm(&guards) {
                match self.project(ctx, Store::Graph, root, path, timeout, &guards) {
                    Ok(()) => self.record(&armed, &[], &[]),
                    Err(failure) => {
                        self.record(&armed, &[Which::Gateway], &[]);
                        tracing::error!(
                            "Sync worker: pinned graph sync failed: {}",
                            failure.kind.log_label()
                        );
                    }
                }
            }
        }
    }

    /// Up to `concurrency` threads drain the files in order; a stopped run takes no more.
    fn sync_concurrently(
        &self,
        ctx: &JobCtx,
        settings: &SyncSettings,
        project_id: &str,
        root: &Path,
        files: VecDeque<IndexedFile>,
        concurrency: usize,
    ) -> usize {
        let workers = concurrency.min(files.len());
        let queue = Mutex::new(files);
        let synced = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    ctx.bind_worker();
                    while ctx.checkpoint().is_ok() {
                        let next = queue
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .pop_front();
                        let Some(file) = next else {
                            break;
                        };
                        if self.sync_pending(ctx, settings, project_id, root, &file) {
                            synced.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        synced.into_inner()
    }

    /// `sync_pending_file` (:422-442): an escaping error is logged and counts as false.
    fn sync_pending(
        &self,
        ctx: &JobCtx,
        settings: &SyncSettings,
        project_id: &str,
        root: &Path,
        file: &IndexedFile,
    ) -> bool {
        match self.sync_file(ctx, settings, project_id, root, file) {
            Ok(did_work) => did_work,
            Err(_) => {
                tracing::error!("Sync worker: failed to sync indexed file");
                false
            }
        }
    }

    /// `_sync_file` (:487-702).
    fn sync_file(
        &self,
        ctx: &JobCtx,
        settings: &SyncSettings,
        project_id: &str,
        root: &Path,
        file: &IndexedFile,
    ) -> Result<bool, Escape> {
        let Some(current) = self
            .store
            .get_file(project_id, &file.file_path)
            .map_err(|error| error.to_string())?
        else {
            return Ok(false);
        };
        if !exists(&root.join(&current.file_path))? {
            return Ok(false);
        }
        let mut did_work = false;
        if !current.vectors_synced
            && settings.embedding_enabled
            && self.projector.is_some()
            && let Some(early) =
                self.sync_vector(ctx, settings, project_id, root, &current, &mut did_work)?
        {
            return Ok(early);
        }
        if !current.graph_synced && settings.graph_enabled && self.projector.is_some() {
            match self.sync_graph(ctx, settings, project_id, root, &current, &mut did_work) {
                Ok(Some(early)) => return Ok(early),
                Ok(None) => {}
                Err(_) => tracing::error!("Sync worker: graph sync failed"),
            }
        }
        Ok(did_work)
    }

    /// The vector half of `_sync_file` (:500-603). `Some` returns from the file early.
    fn sync_vector(
        &self,
        ctx: &JobCtx,
        settings: &SyncSettings,
        project_id: &str,
        root: &Path,
        current: &IndexedFile,
        did_work: &mut bool,
    ) -> Result<Option<bool>, Escape> {
        let guards = [Which::Gateway, Which::Vector];
        let Some(armed) = self.arm(&guards) else {
            return Ok(None);
        };
        let path = &current.file_path;
        if let Err(error) = self.store.mark_vector_attempted(&current.id) {
            self.record(&armed, &[], &[]);
            tracing::error!("Sync worker: vector sync failed: {}", error.log_label());
            return Ok(None);
        }
        let failure = match self.project(
            ctx,
            Store::Vector,
            root,
            path,
            settings.projection_timeout,
            &guards,
        ) {
            Ok(()) => {
                self.record(&armed, &[], &[]);
                // Native CAS owns completion; a superseded skip stays pending.
                *did_work = true;
                return Ok(None);
            }
            Err(failure) => failure,
        };
        let requeue = |which: Which| -> Result<(), Escape> {
            self.record(&armed, &[which], &[]);
            self.store
                .requeue_vector(&current.id)
                .map_err(|error| error.to_string())?;
            tracing::error!(
                "Sync worker: vector sync retries exhausted: {}",
                failure.kind.log_label()
            );
            Ok(())
        };
        match &failure.kind {
            FailureKind::ConfigUnavailable => {
                requeue(Which::Gateway)?;
                return Ok(Some(*did_work));
            }
            FailureKind::Busy => {
                self.record(&armed, &[], &[Which::Vector]);
                log::debug!("Sync worker: vector file lock busy for {path}");
            }
            FailureKind::IndexedFileNotFound { file_path, .. } => {
                self.record(&armed, &[], &[]);
                if !self.file_not_found(project_id, root, file_path, Store::Vector)? {
                    return Ok(Some(false));
                }
            }
            FailureKind::ProjectNotFound => {
                self.record(&armed, &[], &[]);
                self.project_not_found(project_id, root, Store::Vector)?;
                return Ok(Some(false));
            }
            FailureKind::EmbeddingTransport | FailureKind::Timeout | FailureKind::Unavailable => {
                requeue(Which::Vector)?;
            }
            FailureKind::FalkorTransport | FailureKind::Command if failure.transient_text => {
                requeue(Which::Gateway)?;
            }
            FailureKind::FalkorTransport | FailureKind::Command => {
                self.record(&armed, &[], &[]);
                tracing::error!(
                    "Sync worker: vector sync failed: {}",
                    failure.kind.log_label()
                );
            }
        }
        Ok(None)
    }

    /// The graph half of `_sync_file` (:605-702). `Some` returns from the file early; an
    /// `Err` is the outer handler's, which keeps `did_work`.
    fn sync_graph(
        &self,
        ctx: &JobCtx,
        settings: &SyncSettings,
        project_id: &str,
        root: &Path,
        current: &IndexedFile,
        did_work: &mut bool,
    ) -> Result<Option<bool>, Escape> {
        if !needs_graph(current) {
            self.store
                .mark_graph_synced(current)
                .map_err(|error| error.to_string())?;
            *did_work = true;
            return Ok(None);
        }
        let guards = [Which::Gateway];
        let Some(armed) = self.arm(&guards) else {
            return Ok(None);
        };
        let path = &current.file_path;
        if let Err(error) = self.store.mark_graph_attempted(&current.id) {
            self.record(&armed, &[], &[]);
            tracing::error!("Sync worker: graph sync failed: {}", error.log_label());
            return Ok(None);
        }
        let failure = match self.project(
            ctx,
            Store::Graph,
            root,
            path,
            settings.projection_timeout,
            &guards,
        ) {
            Ok(()) => {
                self.record(&armed, &[], &[]);
                // Native CAS owns completion; a superseded skip stays pending.
                *did_work = true;
                return Ok(None);
            }
            Err(failure) => failure,
        };
        match &failure.kind {
            FailureKind::ConfigUnavailable => {
                self.record(&armed, &[Which::Gateway], &[]);
                self.store
                    .requeue_graph(&current.id)
                    .map_err(|error| error.to_string())?;
                tracing::error!(
                    "Sync worker: graph sync retries exhausted: {}",
                    failure.kind.log_label()
                );
                return Ok(Some(*did_work));
            }
            FailureKind::Busy => {
                self.record(&armed, &[], &[]);
                log::debug!("Sync worker: graph file lock busy for {path}");
            }
            FailureKind::IndexedFileNotFound { file_path, .. } => {
                self.record(&armed, &[], &[]);
                if !self.file_not_found(project_id, root, file_path, Store::Graph)? {
                    return Ok(Some(false));
                }
            }
            FailureKind::ProjectNotFound => {
                self.record(&armed, &[], &[]);
                self.project_not_found(project_id, root, Store::Graph)?;
                return Ok(Some(false));
            }
            // Python records these as breaker successes and requeues (:672-683).
            FailureKind::FalkorTransport | FailureKind::Timeout | FailureKind::Unavailable => {
                self.record(&armed, &[], &[]);
                self.store
                    .requeue_graph(&current.id)
                    .map_err(|error| error.to_string())?;
                tracing::error!(
                    "Sync worker: graph sync retries exhausted: {}",
                    failure.kind.log_label()
                );
            }
            FailureKind::EmbeddingTransport | FailureKind::Command => {
                self.record(&armed, &[], &[]);
                tracing::error!(
                    "Sync worker: graph sync failed: {}",
                    failure.kind.log_label()
                );
            }
        }
        Ok(None)
    }

    /// `_handle_indexed_file_not_found` (:217-256): whether the file stays worth syncing.
    fn file_not_found(
        &self,
        project_id: &str,
        root: &Path,
        file_path: &str,
        store: Store,
    ) -> Result<bool, Escape> {
        let kind = store.name();
        let Some(refreshed) = self
            .store
            .get_file(project_id, file_path)
            .map_err(|error| error.to_string())?
        else {
            log::info!(
                "Sync worker: indexed file {file_path} disappeared from project {project_id} during {kind} sync"
            );
            return Ok(false);
        };
        if !is_dir(root)? {
            self.purge(project_id, root)?;
            return Ok(false);
        }
        if !exists(&root.join(&refreshed.file_path))? {
            return Ok(false);
        }
        tracing::warn!(
            "Sync worker: indexed file missing in the projection index for project {project_id} during {kind} sync; leaving it pending for retry"
        );
        Ok(true)
    }

    /// `_handle_project_not_found` (:259-283).
    fn project_not_found(&self, project_id: &str, root: &Path, store: Store) -> Result<(), Escape> {
        if !is_dir(root)? {
            return self.purge(project_id, root);
        }
        tracing::warn!(
            "Sync worker: projection project missing for {project_id} during {} sync",
            store.name()
        );
        Ok(())
    }

    fn purge(&self, project_id: &str, root: &Path) -> Result<(), Escape> {
        self.store
            .purge_missing_project(project_id, root)
            .map_err(|error| error.to_string())
    }
}
