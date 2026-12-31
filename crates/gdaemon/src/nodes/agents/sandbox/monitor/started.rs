//! The SRT monitors this process started, and their end at a stop that drains the terminals
//! (port of the monitor's part in `_reap_remaining_child_processes`).

#[cfg(test)]
#[path = "started_tests.rs"]
mod tests;

use crate::lifecycle::{backend::SupervisorExit, shutdown_intent};
use gobby_core::child::wait_child_exit_unreaped;
use std::{
    collections::BTreeSet,
    path::Path,
    process::Child,
    sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};
use tokio::time::Instant;

/// `CHILD_SWEEP_WAIT_SECONDS`: the wait after each signal.
const SWEEP_WAIT: Duration = Duration::from_millis(500);
/// `AGENT_LISTING_SECONDS`: the bound on listing the active runs.
const LISTING_WAIT: Duration = Duration::from_secs(1);
/// The most time a stop spends on ending the monitors.
pub(crate) const MONITORS_END: Duration = LISTING_WAIT.saturating_add(SWEEP_WAIT.saturating_mul(2));

/// Every monitor of this process.
pub(crate) static MONITORS: LazyLock<Started> = LazyLock::new(Started::default);

/// Pids of started monitors that have not been reaped. A pid leaves the set under the lock its
/// reap runs under, so a signal sent under that lock cannot reach a reused pid.
#[derive(Clone, Default)]
pub(crate) struct Started(Arc<(Mutex<BTreeSet<u32>>, Condvar)>);

impl Started {
    /// Takes over the reap of a monitor that is up; it outlives the launch that started it.
    pub(super) fn track(&self, mut child: Child) {
        let pid = child.id();
        self.lock().insert(pid);
        let started = self.clone();
        thread::spawn(move || {
            let exited = wait_child_exit_unreaped(pid as i32).is_ok();
            let mut pids = started.lock();
            if exited {
                let _ = child.wait();
            }
            pids.remove(&pid);
            drop(pids);
            started.0.1.notify_all();
            // An exit that could not be observed is waited for without the lock.
            let _ = child.wait();
        });
    }

    /// SIGTERM, then SIGKILL, each with [`SWEEP_WAIT`] to exit but none past `end`. Returns the
    /// pids still there. Blocking.
    fn end(&self, end: std::time::Instant) -> Vec<u32> {
        let mut pids = self.lock();
        for signal in [libc::SIGTERM, libc::SIGKILL] {
            for pid in pids.iter() {
                // SAFETY: the pid is a child of this process that is not reaped while the lock
                // is held.
                unsafe { libc::kill(*pid as libc::pid_t, signal) };
            }
            let wait = SWEEP_WAIT.min(end.saturating_duration_since(std::time::Instant::now()));
            pids = self
                .0
                .1
                .wait_timeout_while(pids, wait, |pids| !pids.is_empty())
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        pids.iter().copied().collect()
    }

    /// Ends the monitors by `end` when `exit` stops the terminals for good. A restart keeps them,
    /// and so does a marker that cannot be read or a list of active runs that cannot be had.
    pub(crate) async fn end_at_stop(
        &self,
        exit: Option<SupervisorExit>,
        end: Option<Instant>,
        home: &Path,
        runs_listed: impl Future<Output = bool>,
    ) {
        let (Some(SupervisorExit::StopTerminals), Some(end)) = (exit, end) else {
            return;
        };
        if self.lock().is_empty() || !shutdown_intent::stop_is_final(home).await {
            return;
        }
        if !tokio::time::timeout_at(end.min(Instant::now() + LISTING_WAIT), runs_listed)
            .await
            .unwrap_or(false)
        {
            tracing::warn!(
                target: "gobby.nodes.agents.sandbox",
                "The active agent runs could not be listed; the shared SRT monitor keeps running"
            );
            return;
        }
        let started = self.clone();
        match tokio::task::spawn_blocking(move || started.end(end.into_std())).await {
            Ok(left) if left.is_empty() => {}
            Ok(left) => tracing::warn!(
                target: "gobby.nodes.agents.sandbox",
                "Shared SRT monitors did not exit: {left:?}"
            ),
            Err(error) => tracing::warn!(
                target: "gobby.nodes.agents.sandbox",
                "Ending the shared SRT monitor failed: {error}"
            ),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeSet<u32>> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
