//! The code-index sync worker: the port of src/gobby/code_index/sync_worker.py. Each pass
//! projects pending indexed files and moved overlay pins into the vector and graph
//! projections, retrying transient failures and gating each store behind its breaker.
//! The periodic driver owns the cadence: `step` runs one pass and asks for the interval as
//! its next delay. Dormant: no periodic step registers it until the family is activated.
//!
//! Named difference: Python classified projection failures by exception class plus stderr
//! text (sync_worker.py:44-47, :85-102); here the projector reports a typed
//! [`ProjectionFailure`], and the adapter owns the classification.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::periodic::NativeOutcome;

use super::breaker::{BreakerLimits, SyncCircuitBreaker};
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

/// One failed projection. `transient_text` is set when the failure's text names a hub
/// handshake or daemon reachability timeout; vector sync retries such a failure whatever
/// its kind, except `Timeout` and `Unavailable`, which are always retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionFailure {
    pub kind: FailureKind,
    pub transient_text: bool,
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

/// A store call's failure; a pass that meets `PoolUnavailable` is skipped quietly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    PoolUnavailable(String),
    Other(String),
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

/// The production sleeper: sleeps the calling thread, checking the run's context.
#[derive(Debug, Clone, Copy, Default)]
pub struct ThreadSleeper;

impl Sleeper for ThreadSleeper {
    fn sleep(&self, ctx: &JobCtx, duration: Duration) -> Result<(), Interrupted> {
        let _ = (ctx, duration);
        todo!("ThreadSleeper::sleep")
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

/// The long-lived worker. The gateway breaker is shared with the rest of the daemon; the
/// vector breaker belongs to this worker and outlives each pass.
pub struct SyncWorker {
    store: Arc<dyn SyncStore>,
    projector: Option<Arc<dyn Projector>>,
    sleeper: Arc<dyn Sleeper>,
    gateway: SharedBreaker,
    vector: SharedBreaker,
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
        }
    }

    /// One pass over every indexed project; returns how many files did work.
    pub fn pass(&self, ctx: &JobCtx, settings: &SyncSettings) -> Result<usize, PassError> {
        let _ = (
            ctx,
            settings,
            &self.store,
            &self.projector,
            &self.sleeper,
            &self.gateway,
            &self.vector,
        );
        todo!("SyncWorker::pass")
    }

    /// One driver step: a pass once startup is ready, with the interval as the next delay.
    pub fn step(
        &self,
        ctx: &JobCtx,
        settings: &SyncSettings,
        startup_ready: bool,
    ) -> NativeOutcome {
        let _ = (ctx, settings, startup_ready);
        todo!("SyncWorker::step")
    }
}
