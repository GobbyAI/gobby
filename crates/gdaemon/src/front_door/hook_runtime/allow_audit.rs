//! The configured writer of the rule pass's allow audit lines (telemetry/rule_allow_audit.py:24-238):
//! a bounded drop-newest queue drained by one writer thread, off every runtime, so no pass
//! waits on a write.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use gobby_core::route_family::BoxFut;
use gobby_core::telemetry::Telemetry;
use gobby_workflows::engine::allow_audit;
use gobby_workflows::engine::driver::{
    BlockingBudget, DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
    RuleResult,
};
use gobby_workflows::engine::pass::PassDriver;
use serde_json::{Map, Value};
use tokio::sync::watch;

/// The target the daemon routes to `rule-allow-audit.jsonl` (logging/classify.rs:24).
const AUDIT_TARGET: &str = "gobby.rule_allow_audit";
const QUEUE_CAPACITY_KEY: &str = "logging.allow_audit_queue_capacity";
const SHUTDOWN_TIMEOUT_KEY: &str = "logging.allow_audit_shutdown_timeout_seconds";
/// Python's defaults (config/logging.py:76-83).
const DEFAULT_QUEUE_CAPACITY: usize = 8192;
const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// The channel allocates its slots up front, so a configured capacity is capped here; Python's
/// queue has no cap (recorded difference).
const MAX_QUEUE_CAPACITY: usize = 1 << 20;
/// rule_allow_audit.py:18: write failures warn at most once a minute.
const WRITE_WARNING_INTERVAL: Duration = Duration::from_secs(60);

/// The queue bound and drain deadline, read once when the writer is built: Python ignores a
/// reconfiguration while its writer runs (rule_allow_audit.py:194-203).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AllowAuditSettings {
    pub queue_capacity: usize,
    pub shutdown_timeout: Duration,
}

impl Default for AllowAuditSettings {
    fn default() -> Self {
        Self {
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
        }
    }
}

impl AllowAuditSettings {
    /// The settings in the active config values. A missing or non-positive value keeps its
    /// default, as Python's validators refuse it (config/logging.py:85-108).
    pub fn from_values(values: &Map<String, Value>) -> Self {
        let defaults = Self::default();
        let queue_capacity = values
            .get(QUEUE_CAPACITY_KEY)
            .and_then(Value::as_u64)
            .filter(|capacity| *capacity > 0)
            .map_or(defaults.queue_capacity, |capacity| {
                usize::try_from(capacity).map_or(MAX_QUEUE_CAPACITY, |capacity| {
                    capacity.min(MAX_QUEUE_CAPACITY)
                })
            });
        let shutdown_timeout = values
            .get(SHUTDOWN_TIMEOUT_KEY)
            .and_then(Value::as_f64)
            .filter(|seconds| *seconds > 0.0)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .unwrap_or(defaults.shutdown_timeout);
        Self {
            queue_capacity,
            shutdown_timeout,
        }
    }
}

/// What became of the lines offered so far (rule_allow_audit.py's dropped-lines and
/// write-error counters).
///
/// `submitted` counts lines whose submission call returned successfully. For the configured
/// writer that call is a tracing event, which acknowledges neither that the event passed the
/// level filter nor that it reached the file: the log sink reports its own I/O failures on
/// stderr (logging/layer.rs:256-266), as Python's handler does for the `_audit_logger.info`
/// call its writer submits each line to (rule_allow_audit.py:187-188).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AllowAuditCounts {
    pub submitted: u64,
    /// Lines whose submission call failed.
    pub submit_errors: u64,
    /// Lines refused because the queue was full.
    pub dropped_overflow: u64,
    /// Lines refused after shutdown began, or left undrained at its deadline.
    pub dropped_shutdown: u64,
}

/// One line's submission. A failure is counted and the line is gone.
pub type LineWriter = Box<dyn FnMut(&str) -> io::Result<()> + Send>;

/// The allow audit writer. Clones share one queue and one writer thread.
#[derive(Clone)]
pub struct AllowAudit(Arc<Shared>);

struct Shared {
    sender: Mutex<Option<SyncSender<String>>>,
    /// Turns true when the writer thread exits. Each shutdown call watches its own clone, so a
    /// cancelled call takes nothing from a later one.
    finished: watch::Receiver<bool>,
    /// Fixed by the first shutdown call: every call waits for the same instant.
    deadline: Mutex<Option<tokio::time::Instant>>,
    /// Whether the lines left at the deadline are already counted. Every shutdown call reads
    /// its counts under this lock, so none returns before the count is published.
    residual_counted: Mutex<bool>,
    counters: Arc<Counters>,
    shutdown_timeout: Duration,
}

#[derive(Default)]
struct Counters {
    accepted: AtomicU64,
    submitted: AtomicU64,
    submit_errors: AtomicU64,
    dropped_overflow: AtomicU64,
    dropped_shutdown: AtomicU64,
    /// Set at the drain deadline: the writer skips what is still queued.
    discard: AtomicBool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn bump(counter: &AtomicU64, by: u64) {
    counter.fetch_add(by, Ordering::Relaxed);
}

impl AllowAudit {
    /// The writer that logs each line on the audit target.
    pub fn configured(settings: AllowAuditSettings) -> Self {
        Self::with_writer(
            settings,
            Box::new(|line| {
                tracing::info!(target: AUDIT_TARGET, "{line}");
                Ok(())
            }),
        )
    }

    /// The writer that hands each line to `write` on its own thread.
    pub fn with_writer(settings: AllowAuditSettings, mut write: LineWriter) -> Self {
        let (sender, receiver) = sync_channel::<String>(settings.queue_capacity);
        let (finished, finished_receiver) = watch::channel(false);
        let counters = Arc::new(Counters::default());
        let thread_counters = Arc::clone(&counters);
        let spawned = std::thread::Builder::new()
            .name("rule-allow-audit-writer".to_owned())
            .spawn(move || {
                let mut warned: Option<Instant> = None;
                for line in receiver {
                    if thread_counters.discard.load(Ordering::Acquire) {
                        continue;
                    }
                    match write(&line) {
                        Ok(()) => bump(&thread_counters.submitted, 1),
                        Err(error) => {
                            bump(&thread_counters.submit_errors, 1);
                            if warned.is_none_or(|at| at.elapsed() >= WRITE_WARNING_INTERVAL) {
                                warned = Some(Instant::now());
                                tracing::warn!("Failed to write rule allow audit line: {error}");
                            }
                        }
                    }
                }
                finished.send_replace(true);
            });
        // Without its thread the receiver is gone, so every offer is refused and counted.
        if let Err(error) = spawned {
            tracing::warn!("Rule allow audit writer did not start: {error}");
        }
        Self(Arc::new(Shared {
            sender: Mutex::new(Some(sender)),
            finished: finished_receiver,
            deadline: Mutex::new(None),
            residual_counted: Mutex::new(false),
            counters,
            shutdown_timeout: settings.shutdown_timeout,
        }))
    }

    /// The configured drain limit of [`Self::shutdown`].
    pub(crate) fn shutdown_timeout(&self) -> Duration {
        self.0.shutdown_timeout
    }

    /// Queue `line` without waiting. A full queue drops it (newest first, as Python's
    /// `put_nowait`); after shutdown it is refused.
    pub fn offer(&self, line: String) -> io::Result<()> {
        let counters = &self.0.counters;
        let sender = lock(&self.0.sender);
        let Some(sender) = sender.as_ref() else {
            bump(&counters.dropped_shutdown, 1);
            return Err(io::Error::other("rule allow audit is shut down"));
        };
        match sender.try_send(line) {
            Ok(()) => {
                bump(&counters.accepted, 1);
                Ok(())
            }
            Err(TrySendError::Full(_)) => {
                bump(&counters.dropped_overflow, 1);
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            }
            Err(TrySendError::Disconnected(_)) => {
                bump(&counters.dropped_shutdown, 1);
                Err(io::Error::other("rule allow audit writer is gone"))
            }
        }
    }

    /// Stop accepting lines and drain the accepted ones within the configured deadline
    /// (rule_allow_audit.py:89-147). What is left at the deadline is dropped and counted once;
    /// a line already being submitted may finish and count as submitted too.
    ///
    /// The first call fixes the deadline. A cancelled call changes nothing else, and every
    /// call, overlapping or later, returns only once the writer has exited or that deadline
    /// has passed.
    pub async fn shutdown(&self) -> AllowAuditCounts {
        drop(lock(&self.0.sender).take());
        let deadline = *lock(&self.0.deadline)
            .get_or_insert_with(|| tokio::time::Instant::now() + self.0.shutdown_timeout);
        let mut finished = self.0.finished.clone();
        // A writer gone without saying so (it panicked or never started) is finished too.
        let timed_out = tokio::time::timeout_at(deadline, finished.wait_for(|done| *done))
            .await
            .is_err();
        let mut residual_counted = lock(&self.0.residual_counted);
        if timed_out && !*residual_counted {
            *residual_counted = true;
            let counters = &self.0.counters;
            counters.discard.store(true, Ordering::Release);
            let settled = counters.submitted.load(Ordering::Relaxed)
                + counters.submit_errors.load(Ordering::Relaxed);
            let residual = counters
                .accepted
                .load(Ordering::Relaxed)
                .saturating_sub(settled);
            bump(&counters.dropped_shutdown, residual);
        }
        let counts = self.counts();
        drop(residual_counted);
        counts
    }

    pub fn counts(&self) -> AllowAuditCounts {
        let counters = &self.0.counters;
        AllowAuditCounts {
            submitted: counters.submitted.load(Ordering::Relaxed),
            submit_errors: counters.submit_errors.load(Ordering::Relaxed),
            dropped_overflow: counters.dropped_overflow.load(Ordering::Relaxed),
            dropped_shutdown: counters.dropped_shutdown.load(Ordering::Relaxed),
        }
    }
}

/// A driver whose completed passes offer their allow records to the writer. The outcome is
/// returned unchanged, whatever becomes of its lines.
pub(super) struct AuditedDriver<D> {
    pub(super) driver: D,
    pub(super) audit: AllowAudit,
}

impl<D: RuleDriver> RuleDriver for AuditedDriver<D> {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        self.evaluate_within(input, None)
    }

    fn evaluate_within<'a>(
        &'a self,
        input: DriverInput<'a>,
        budget: Option<&'a BlockingBudget>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        Box::pin(async move {
            let outcome = self.driver.evaluate_within(input, budget).await?;
            let telemetry = Telemetry::global();
            for record in &outcome.audit_records {
                let result = match record.result {
                    RuleResult::Allow => "allow",
                    RuleResult::Block => "block",
                };
                let labels = [("result", result), ("rule", record.rule_name.as_str())];
                telemetry.inc_counter("rule_evaluations_total", &labels, 1);
                telemetry.observe_histogram(
                    "rule_evaluation_duration_seconds",
                    &labels,
                    record.latency_ms / 1000.0,
                );
            }
            // Python stamps each line in UTC with its offset (rule_allow_audit.py:68).
            let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false);
            Ok(allow_audit::complete(outcome, &timestamp, |line| {
                self.audit.offer(line)
            }))
        })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        self.driver.outcome_snapshot()
    }

    fn installed_pass(&self) -> Option<Arc<PassDriver>> {
        self.driver.installed_pass()
    }
}
