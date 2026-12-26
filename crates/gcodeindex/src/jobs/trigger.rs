//! The edit trigger: batches the files edits notify, per checkout root, and indexes each
//! batch in process on the hub's own disk. Port of src/gobby/code_index/trigger.py
//! (`CodeIndexTrigger`, D18).
//!
//! `notify_file_changed` is synchronous and only records the file, so the hook path calls
//! it inline. The registered tick starts each ready root's batch on its own thread, through
//! `gobby_code::node::hub::job_trigger::index_files`, and applies the outcome as Python's
//! `_flush` does: a run that indexed a file clears the root's backoff; busy files and failed
//! runs retry after a delay that starts at 1 s and doubles to 30 s; a checkout refusal
//! suspends the root until its markers, its overlay id or a pending file changes. As Python's
//! child did, a batch first runs the work earlier runs queued for its root, and deletes a
//! removed overlay file's versions from the graph.
//!
//! Deliberate differences from Python's trigger:
//! - A batch starts at the next tick instead of the event loop's next turn.
//! - A root runs one batch at a time; Python overlaps disjoint batches of one root.
//! - No 30 s kill: in-process indexing cannot be killed.
//! - No project id argument: identity comes from the root's markers.
//! - A path outside the root is dropped; Python passes it on and the batch fails on every retry.
//! - A root that does not exist is dropped; Python retries it without end.
//! - `code_index.enabled` false drops pending files; Python builds no trigger then.
//! - No daemon-config breaker and no maintenance launch: the run needs neither a daemon
//!   config fetch nor a child grant.

use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub use gobby_code::node::hub::job_trigger::TriggerError;
use gobby_code::node::hub::job_trigger::{batch_path, log_line, log_root, overlay_project_id};

use super::child::redact;

#[cfg(windows)]
#[path = "trigger/windows.rs"]
mod windows;
#[cfg(windows)]
use windows::{FileVersion, file_version, same_file_version};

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

/// Python's `_file_version`: the device, inode, size, and modification and change times in
/// nanoseconds. `None` for a file that cannot be read.
#[cfg(unix)]
type FileVersion = Option<(u64, u64, u64, i128, i128)>;

#[cfg(unix)]
fn file_version(root: &Path, file: &Path) -> FileVersion {
    let stat = std::fs::metadata(root.join(file)).ok()?;
    let nanos = |secs: i64, nanos: i64| i128::from(secs) * 1_000_000_000 + i128::from(nanos);
    Some((
        stat.dev(),
        stat.ino(),
        stat.size(),
        nanos(stat.mtime(), stat.mtime_nsec()),
        nanos(stat.ctime(), stat.ctime_nsec()),
    ))
}

#[cfg(unix)]
fn same_file_version(before: &FileVersion, after: &FileVersion) -> bool {
    before == after
}

/// What a refused root looked like. The root stays suspended while it still looks so.
#[derive(Debug)]
struct Suspension {
    overlay_id: Option<String>,
    markers: [FileVersion; 2],
    files: BTreeMap<PathBuf, FileVersion>,
}

impl Suspension {
    fn of(root: &Path, files: &BTreeSet<PathBuf>) -> Self {
        Self {
            overlay_id: overlay_project_id(root),
            markers: marker_versions(root),
            files: files
                .iter()
                .map(|file| (file.clone(), file_version(root, file)))
                .collect(),
        }
    }

    /// Whether a notice for `file` changes nothing the refusal rested on.
    fn holds(&self, root: &Path, file: &Path) -> bool {
        self.overlay_id == overlay_project_id(root)
            && self
                .markers
                .iter()
                .zip(marker_versions(root))
                .all(|(before, after)| same_file_version(before, &after))
            && self
                .files
                .get(file)
                .is_some_and(|before| same_file_version(before, &file_version(root, file)))
    }
}

fn marker_versions(root: &Path) -> [FileVersion; 2] {
    CHECKOUT_MARKERS.map(|marker| file_version(root, Path::new(marker)))
}

#[derive(Debug, Default)]
struct RootState {
    pending: BTreeSet<PathBuf>,
    running: bool,
    /// When a retry may start. `None` starts at the next tick.
    retry_at: Option<Instant>,
    /// The next retry's delay, kept until a run indexes a file.
    retry_delay: Option<Duration>,
    suspended: Option<Suspension>,
}

impl RootState {
    fn clear_backoff(&mut self) {
        self.retry_at = None;
        self.retry_delay = None;
    }

    /// `_requeue_for_retry`: returns `files` to pending and backs off.
    fn requeue(&mut self, now: Instant, files: Vec<PathBuf>) {
        self.pending.extend(files);
        let delay = self.retry_delay.unwrap_or(RETRY_BASE);
        self.retry_delay = Some((delay * 2).min(RETRY_MAX));
        self.retry_at = Some(now + delay);
    }

    /// `_suspend_checkout_failure`: keeps `files` without retrying them. A file notified
    /// during the run has not been tried yet, so the root then gets one more batch.
    fn refuse(&mut self, root: &Path, files: Vec<PathBuf>) {
        let notified_during_run = !self.pending.is_empty();
        self.pending.extend(files);
        if !notified_during_run {
            self.clear_backoff();
            self.suspended = Some(Suspension::of(root, &self.pending));
        }
    }

    fn ready(&self, now: Instant) -> bool {
        !self.running
            && self.suspended.is_none()
            && !self.pending.is_empty()
            && self.retry_at.is_none_or(|at| at <= now)
    }
}

/// The trigger's per-root state behind one lock.
#[derive(Debug, Default)]
pub struct EditTrigger {
    roots: Mutex<BTreeMap<PathBuf, RootState>>,
    pub(super) slot: super::JobSlot,
    pub(super) changed: tokio::sync::Notify,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl EditTrigger {
    pub fn new() -> Self {
        Self::default()
    }

    /// No code that can panic leaves a root half-changed, so a poisoned lock stays usable.
    fn roots(&self) -> MutexGuard<'_, BTreeMap<PathBuf, RootState>> {
        self.roots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records an edited file under its canonical root. `file` may be absolute or relative to
    /// `root`; the root itself, a directory and a path outside the root are dropped.
    pub fn notify_file_changed(&self, root: &Path, file: &Path) {
        let Ok(root) = root.canonicalize() else {
            log::debug!("Ignoring a code index notification for a missing root");
            return;
        };
        let Some(file) = batch_path(&root, file) else {
            log::debug!(
                "Ignoring a code index notification at {} that names no file of the root",
                log_root(&root)
            );
            return;
        };
        let mut roots = self.roots();
        let state = roots.entry(root.clone()).or_default();
        if state
            .suspended
            .as_ref()
            .is_some_and(|suspended| !suspended.holds(&root, &file))
        {
            state.suspended = None;
            state.clear_backoff();
        }
        state.pending.insert(file);
        self.changed.notify_one();
    }

    /// Whether a tick at `now` would start a batch.
    pub fn is_ready(&self, now: Instant) -> bool {
        self.roots().values().any(|state| state.ready(now))
    }

    /// Hands each ready root's pending files to `start`: a root with pending files, no run in
    /// flight, no suspension and its retry time passed. With `enabled` false it drops every
    /// pending file and starts nothing.
    pub fn tick_at(&self, now: Instant, enabled: bool, start: impl FnMut(Batch)) {
        self.ready_batches(now, enabled, usize::MAX)
            .into_iter()
            .for_each(start);
    }

    fn ready_batches(&self, now: Instant, enabled: bool, limit: usize) -> Vec<Batch> {
        let mut roots = self.roots();
        if !enabled {
            roots.retain(|_, state| state.running);
            for state in roots.values_mut() {
                state.pending.clear();
            }
            return Vec::new();
        }
        roots
            .iter_mut()
            .filter(|(_, state)| state.ready(now))
            .take(limit)
            .map(|(root, state)| {
                state.running = true;
                state.retry_at = None;
                Batch {
                    root: root.clone(),
                    files: std::mem::take(&mut state.pending).into_iter().collect(),
                }
            })
            .collect()
    }

    /// Applies a started batch's outcome at `now` and clears the root's in-flight flag.
    pub fn finish_at(&self, now: Instant, batch: Batch, result: RunResult) {
        let Batch { root, files } = batch;
        if let Err(error) = &result {
            log::warn!("{}", batch_warning(&root, error));
        }
        let mut roots = self.roots();
        let state = roots.entry(root.clone()).or_default();
        state.running = false;
        match result {
            Ok(busy) => {
                if busy.len() < files.len() {
                    state.clear_backoff();
                }
                if !busy.is_empty() {
                    state.requeue(now, busy);
                }
            }
            Err(TriggerError::Checkout(_)) => state.refuse(&root, files),
            Err(TriggerError::Failed(_)) => state.requeue(now, files),
        }
        if state.pending.is_empty() {
            roots.remove(&root);
        }
    }

    /// The registered tick: starts each ready batch on a named thread that calls `run` and
    /// applies its outcome. A run that panics, or a thread that cannot start, returns its
    /// files to pending as a failed run. Returns the started threads.
    pub fn tick<F>(self: &Arc<Self>, enabled: bool, run: Arc<F>) -> Vec<JoinHandle<()>>
    where
        F: Fn(&Batch) -> RunResult + Send + Sync + 'static,
    {
        let mut threads = Vec::new();
        self.tick_at(Instant::now(), enabled, |batch| {
            let run = Arc::clone(&run);
            if let Some(thread) = self.spawn(batch, move |batch| run(batch)) {
                threads.push(thread);
            }
        });
        threads
    }

    fn spawn(
        self: &Arc<Self>,
        batch: Batch,
        run: impl Fn(&Batch) -> RunResult + Send + 'static,
    ) -> Option<JoinHandle<()>> {
        let in_flight = InFlight {
            trigger: Arc::clone(self),
            batch: Some(batch),
        };
        let trigger = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name(RUN_THREAD.to_owned())
            .spawn(move || {
                in_flight.run(&run);
                trigger.changed.notify_one();
            });
        // A refused spawn drops the batch and requeues its files.
        spawned
            .map_err(|error| log::warn!("Code index edit thread could not start: {error}"))
            .ok()
    }

    /// Each native start has its own settings and lease admission. Keep the
    /// handles in the shared trigger even if the driver drops its future.
    pub(super) fn start_one(
        self: &Arc<Self>,
        enabled: bool,
        run: impl Fn(&Batch) -> RunResult + Send + 'static,
    ) -> bool {
        let Some(batch) = self.ready_batches(Instant::now(), enabled, 1).pop() else {
            return false;
        };
        let Some(thread) = self.spawn(batch, run) else {
            return false;
        };
        self.workers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(thread);
        true
    }

    pub(super) fn busy(&self) -> bool {
        let mut workers = self.workers.lock().unwrap_or_else(PoisonError::into_inner);
        let mut index = 0;
        while index < workers.len() {
            if workers[index].is_finished() {
                let _ = workers.swap_remove(index).join();
            } else {
                index += 1;
            }
        }
        !workers.is_empty()
    }
}

/// The warning a batch at `root` that indexed nothing logs: one line of bounded length,
/// without credentials. The error is redacted whole and only then cut.
pub(super) fn batch_warning(root: &Path, error: &TriggerError) -> String {
    format!(
        "Code index edit batch at {}: {}",
        log_root(root),
        log_line(&redact(&error.to_string()))
    )
}

/// A started batch. Dropped without an outcome, by a panic or a thread that never started,
/// it finishes as a failed run.
struct InFlight {
    trigger: Arc<EditTrigger>,
    batch: Option<Batch>,
}

impl InFlight {
    fn run(mut self, run: &impl Fn(&Batch) -> RunResult) {
        if let Some(result) = self.batch.as_ref().map(run) {
            self.finish(result);
        }
    }

    fn finish(&mut self, result: RunResult) {
        if let Some(batch) = self.batch.take() {
            self.trigger.finish_at(Instant::now(), batch, result);
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.finish(Err(TriggerError::Failed(
            "the run ended without an outcome".to_string(),
        )));
    }
}
