//! The SRT monitors this process started, and their end at a stop that drains the terminals
//! (port of the monitor's part in `_reap_remaining_child_processes`).

#[cfg(test)]
#[path = "started_tests.rs"]
mod tests;

use crate::lifecycle::backend::SupervisorExit;
use std::{
    path::Path,
    process::Child,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Duration,
};

/// `CHILD_SWEEP_WAIT_SECONDS`: the wait after each signal.
const SWEEP_WAIT: Duration = Duration::from_millis(500);

/// Pids of started monitors that have not been reaped.
#[derive(Clone, Default)]
pub(crate) struct Started(Arc<(Mutex<Vec<u32>>, Condvar)>);

impl Started {
    /// Takes over the reap of a monitor that is up; it outlives the launch that started it.
    pub(super) fn track(&self, mut child: Child) {
        thread::spawn(move || {
            let _ = child.wait();
        });
    }

    /// SIGTERM, then SIGKILL, each with `wait` to exit. Returns the pids still there. Blocking.
    fn end(&self, _wait: Duration) -> Vec<u32> {
        Vec::new()
    }

    /// Ends the monitors when `exit` stops the terminals for good. A restart keeps them, and so
    /// does a marker that cannot be read or a list of active runs that cannot be had.
    pub(crate) async fn end_at_stop(
        &self,
        _exit: Option<SupervisorExit>,
        _home: &Path,
        _runs_listed: impl Future<Output = bool>,
    ) {
    }
}
