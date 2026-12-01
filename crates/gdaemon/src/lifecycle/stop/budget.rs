//! The Rust-mode stop budget: each allocation, cited to the Python constant it follows.
//!
//! The worker gets Python's whole shutdown allowance from SIGTERM, and gdaemon's own teardown
//! follows it, so a stop ends half a second inside the CLI's SIGKILL escalation. The tests
//! re-read the Python constants at test time.

use std::future::Future;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

/// `runner_lifecycle_shutdown.py` `_OVERALL_SHUTDOWN_DEADLINE_SECONDS`.
pub const OVERALL: Duration = Duration::from_secs(10);
/// `runner_lifecycle_shutdown.py` `_HTTP_REQUEST_TASK_CANCEL_TIMEOUT_SECONDS`, spent twice: the
/// request cancel, then the server wait.
pub const HTTP_CANCEL: Duration = Duration::from_secs(1);
/// `shutdown_budget.py` `DEADLINE_CHILD_REAP_BUDGET_SECONDS`.
pub const CHILD_REAP_TAIL: Duration = Duration::from_secs(8);
/// `runner_lifecycle_shutdown.py` `_FINALIZER_SETTLE_SECONDS`.
pub const FINALIZER_SETTLE: Duration = Duration::from_secs(3);
/// `runner_shutdown_storage.py`: the coverage, database and worktree-delete joins (1 + 2 + 1).
pub const EXECUTOR_JOINS: Duration = Duration::from_secs(4);
/// Python's pinned worst case, summed as `tests/test_shutdown_budget.py` sums it.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(27);
/// The Rust-mode sweep and reap after the worker wait.
pub const KILL_REAP: Duration = Duration::from_millis(500);
/// The marker write after an HTTP stop commits; a signal stop writes none.
pub const MARKER_IO: Duration = Duration::from_millis(400);
/// The driver's wake and SIGTERM, so SIGTERM goes out by t0 + 0.5 s.
pub const SIGNAL_DISPATCH: Duration = Duration::from_millis(100);
/// Python's shutdown entry after SIGTERM, while a frame may still be decoded or answered.
pub const ENTRY_SLACK: Duration = Duration::from_secs(1);
/// The worker wait from SIGTERM: the entry slack, then Python's whole allowance.
pub const WORKER_WAIT: Duration = Duration::from_secs(28);
/// gdaemon's teardown after the worker exits: jobs, lease, guard and services.
pub const T1_JOBS: Duration = Duration::from_millis(250);
pub const T2_LEASE: Duration = Duration::from_secs(1);
pub const T3_GUARD: Duration = Duration::from_millis(250);
pub const T4_SERVICES: Duration = Duration::from_secs(1);
pub const TEARDOWN: Duration = Duration::from_millis(2500);
/// `shutdown_budget.py` `DAEMON_STOP_ESCALATION_SECONDS`: the CLI's SIGKILL after SIGTERM.
pub const ESCALATION: Duration = Duration::from_secs(32);
/// The Rust-mode margin inside the escalation; Python's own is `SHUTDOWN_MARGIN_SECONDS`.
pub const RUST_MARGIN: Duration = Duration::from_millis(500);
/// The end of every stop, measured from t0.
pub const TEARDOWN_END: Duration = Duration::from_millis(31500);
/// `daemon_notices.py` `NOTICE_TIMEOUT_SECONDS`.
pub const NOTICE: Duration = Duration::from_secs(5);
/// An op's budget is its Rust wait less this grace, so its reply arrives inside the wait.
pub const OP_REPLY_GRACE: Duration = Duration::from_millis(500);

/// One stop's absolute deadlines, all measured from `t0`, when the stop committed.
#[derive(Clone, Copy, Debug)]
pub struct StopBudget {
    pub t0: Instant,
    /// The latest SIGTERM: t0 + MARKER_IO + SIGNAL_DISPATCH.
    pub sigterm_cap: Instant,
    /// The end of the stop: t0 + TEARDOWN_END.
    pub teardown: Instant,
    /// The worker wait from SIGTERM: WORKER_WAIT, or a test's shorter wait.
    pub worker_wait: Duration,
}

impl StopBudget {
    pub fn starting(t0: Instant) -> Self {
        Self {
            t0,
            sigterm_cap: t0 + MARKER_IO + SIGNAL_DISPATCH,
            teardown: t0 + TEARDOWN_END,
            worker_wait: WORKER_WAIT,
        }
    }

    /// The marker write's deadline: t0 + MARKER_IO, or MARKER_IO from a driver that started
    /// after that point (a stop during a spawn).
    pub fn marker_deadline(&self, driver_start: Instant) -> Instant {
        let in_time = self.t0 + MARKER_IO;
        if driver_start < in_time {
            in_time
        } else {
            driver_start + MARKER_IO
        }
    }

    /// The worker wait's end: `worker_wait` from SIGTERM, with SIGTERM counted no later than
    /// `sigterm_cap`, so it is at most t0 + 28.5 s.
    pub fn worker_deadline(&self, sigterm_at: Instant) -> Instant {
        sigterm_at.min(self.sigterm_cap) + self.worker_wait
    }

    /// The reap's end: KILL_REAP after the worker deadline.
    pub fn reap_end(&self, sigterm_at: Instant) -> Instant {
        self.worker_deadline(sigterm_at) + KILL_REAP
    }
}

/// The worker deadline of a drain outside a stop (lease loss, a lost reply): WORKER_WAIT from
/// SIGTERM.
pub fn from_sigterm(sigterm_at: Instant) -> Instant {
    sigterm_at + WORKER_WAIT
}

/// Runs `work` to `end`: None when `end` cut it. Without an end it runs to its own.
pub(crate) async fn by_end<T>(end: Option<Instant>, work: impl Future<Output = T>) -> Option<T> {
    match end {
        Some(end) => timeout_at(end, work).await.ok(),
        None => Some(work.await),
    }
}

#[cfg(test)]
mod tests;
