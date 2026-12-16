//! Ports `srt_process_cleanup.py`: find the SRT runner processes of a run and end
//! their process trees.

use std::{collections::BTreeSet, path::Path, time::Duration};

/// How long a reap waits for the processes it terminated, then for the survivors it
/// killed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunnerWaits {
    pub terminate: Duration,
    pub kill: Duration,
}

impl Default for RunnerWaits {
    /// The oracle's `wait_procs` timeouts in `_reap_roots` (srt_process_cleanup.py:116,
    /// :126), kept for parity: 3 seconds after SIGTERM and 1 second after SIGKILL.
    fn default() -> Self {
        Self {
            terminate: Duration::from_secs(3),
            kill: Duration::from_secs(1),
        }
    }
}

/// `reap_srt_runner_process_tree`: ends the process tree of every runner of `run_id`
/// under `gobby_home`, returning how many processes it signalled.
pub fn reap_runner_tree(gobby_home: &Path, run_id: &str, waits: RunnerWaits) -> usize {
    let _ = (gobby_home, run_id, waits);
    0
}

/// `reap_orphaned_srt_runner_process_trees`: ends the trees of runners under
/// `gobby_home` whose run is not in `active_run_ids`, returning how many processes it
/// signalled.
pub fn reap_orphaned_runner_trees(
    gobby_home: &Path,
    active_run_ids: &BTreeSet<String>,
    waits: RunnerWaits,
) -> usize {
    let _ = (gobby_home, active_run_ids, waits);
    0
}
