//! The edit trigger: batches the files edits notify, per checkout root, and indexes each
//! batch in process on the hub's own disk. Port of src/gobby/code_index/trigger.py
//! (`CodeIndexTrigger`, D18).
//!
//! `notify_file_changed` is synchronous and only records the file, so the hook path calls
//! it inline. The registered tick starts each ready root's batch on its own thread, through
//! `gobby_code::node::hub::job_trigger::index_files`, and applies the outcome as Python's
//! `_flush` does: a run that indexed a file clears the root's backoff; busy files and failed
//! runs retry after a delay that starts at 1 s and doubles to 30 s; a checkout refusal
//! suspends the root until its markers, its overlay id or a pending file changes.
//!
//! Deliberate differences from Python's trigger:
//! - A batch starts at the next tick instead of the event loop's next turn.
//! - A root runs one batch at a time; Python overlaps disjoint batches of one root.
//! - No 30 s kill: in-process indexing cannot be killed.
//! - No project id argument: identity comes from the root's markers.
//! - A path outside the root is dropped; Python passes it on and the batch fails on every retry.
//! - `code_index.enabled` false drops pending files; Python builds no trigger then.
//! - No daemon-config breaker and no maintenance launch: the run needs neither a daemon
//!   config fetch nor a child grant.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub use gobby_code::node::hub::job_trigger::TriggerError;

/// First retry delay after a failed or busy batch (Python's `retry_base_seconds`).
pub const RETRY_BASE: Duration = Duration::from_secs(1);
/// Cap on the doubling retry delay (Python's `retry_max_seconds`).
pub const RETRY_MAX: Duration = Duration::from_secs(30);
/// Files whose change lifts a checkout suspension, relative to the root.
pub const CHECKOUT_MARKERS: [&str; 2] = [".gobby/isolation.json", ".gobby/project.json"];
/// Name of the thread a batch runs on.
pub const RUN_THREAD: &str = "code-index-trigger";

/// One root's files, relative to the root and sorted, handed to a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub root: PathBuf,
    pub files: Vec<PathBuf>,
}

/// A run's outcome: the files another run kept busy, or why nothing was indexed.
pub type RunResult = Result<Vec<PathBuf>, TriggerError>;

/// The trigger's per-root state behind one lock.
#[derive(Debug, Default)]
pub struct EditTrigger {}

impl EditTrigger {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records an edited file under its canonical root. `file` may be absolute or relative to
    /// `root`; the root itself, a directory and a path outside the root are dropped.
    pub fn notify_file_changed(&self, _root: &Path, _file: &Path) {}

    /// Hands each ready root's pending files to `start`: a root with pending files, no run in
    /// flight, no suspension and its retry time passed. With `enabled` false it drops every
    /// pending file and starts nothing.
    pub fn tick_at(&self, _now: Instant, _enabled: bool, _start: impl FnMut(Batch)) {}

    /// Applies a started batch's outcome at `now` and clears the root's in-flight flag.
    pub fn finish_at(&self, _now: Instant, _batch: Batch, _result: RunResult) {}

    /// The registered tick: starts each ready batch on a named thread that calls `run` and
    /// applies its outcome. A run that panics, or a thread that cannot start, returns its
    /// files to pending as a failed run. Returns the started threads.
    pub fn tick<F>(self: &Arc<Self>, _enabled: bool, _run: Arc<F>) -> Vec<JoinHandle<()>>
    where
        F: Fn(&Batch) -> RunResult + Send + Sync + 'static,
    {
        Vec::new()
    }
}
