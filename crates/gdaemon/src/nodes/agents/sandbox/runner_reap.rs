//! Ports `srt_process_cleanup.py`: find the SRT runner processes of a run and end
//! their process trees.
//!
//! Both runner path prefixes come from the passed Gobby home only. Python also matches
//! the process-global managed root; that is deliberately not ported, so a caller (or a
//! test) can never reach runners of another home.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    thread::sleep,
    time::{Duration, Instant},
};

use gobby_core::process_identity::table;

use super::paths::managed_execution_root;
use super::runtime::{SRT_SETTINGS_RELATIVE_PATH, SRT_VIOLATIONS_RELATIVE_PATH};

/// How often a wait re-reads the process table.
const POLL: Duration = Duration::from_millis(20);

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
    discover_runners(gobby_home)
        .remove(run_id)
        .map_or(0, |roots| reap_roots(&roots, waits))
}

/// `reap_orphaned_srt_runner_process_trees`: ends the trees of runners under
/// `gobby_home` whose run is not in `active_run_ids`, returning how many processes it
/// signalled.
pub fn reap_orphaned_runner_trees(
    gobby_home: &Path,
    active_run_ids: &BTreeSet<String>,
    waits: RunnerWaits,
) -> usize {
    discover_runners(gobby_home)
        .into_iter()
        .filter(|(run_id, _)| !active_run_ids.contains(run_id))
        .map(|(_, roots)| reap_roots(&roots, waits))
        .sum()
}

/// A process seen at discovery, with the start time that tells it from a later process
/// given the same pid.
#[derive(Debug, Clone, Copy)]
struct Seen {
    pid: u32,
    started: f64,
}

impl Seen {
    fn observe(pid: u32) -> Option<Self> {
        table::start_time(pid).map(|started| Self { pid, started })
    }

    /// Still the process discovered, and not a zombie.
    fn running(self) -> bool {
        table::is_alive(self.pid) && table::start_time(self.pid) == Some(self.started)
    }

    fn signal(self, signal: libc::c_int) {
        let Ok(pid) = libc::pid_t::try_from(self.pid) else {
            return;
        };
        if pid > 0 && self.running() {
            // SAFETY: kill takes plain integers; `pid` is positive, so it names one
            // process, the one discovered, as its start time was just rechecked.
            unsafe { libc::kill(pid, signal) };
        }
    }
}

/// `_discover_runner_roots`: runner pids by the run their argv names.
fn discover_runners(gobby_home: &Path) -> BTreeMap<String, Vec<u32>> {
    let prefixes = [
        gobby_home.join("run").join("sandbox"),
        managed_execution_root(gobby_home),
    ]
    .map(|root| format!("{}/", root.to_string_lossy().trim_end_matches('/')));
    let mut runners: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for pid in table::process_ids().unwrap_or_default() {
        let Some(argv) = table::cmdline(pid) else {
            continue;
        };
        if let Some(run_id) = run_id_from_cmdline(&argv, &prefixes) {
            runners.entry(run_id).or_default().push(pid);
        }
    }
    runners
}

/// `_run_id_from_cmdline`: the one run whose settings or violation log a `runner.mjs`
/// argv names under either prefix, or `None` for no run or more than one.
fn run_id_from_cmdline(argv: &[String], prefixes: &[String; 2]) -> Option<String> {
    let args: Vec<String> = argv.iter().map(|arg| arg.replace('\\', "/")).collect();
    if !args
        .iter()
        .any(|arg| arg.rsplit('/').next() == Some("runner.mjs"))
    {
        return None;
    }
    let mut run_ids = BTreeSet::new();
    for arg in &args {
        let policy_path = arg.split_once('=').map_or(arg.as_str(), |(_, value)| value);
        let Some(relative) = prefixes
            .iter()
            .find_map(|prefix| policy_path.strip_prefix(prefix.as_str()))
        else {
            continue;
        };
        if let Some((run_id, policy_relative)) = relative.split_once('/')
            && !run_id.is_empty()
            && [SRT_SETTINGS_RELATIVE_PATH, SRT_VIOLATIONS_RELATIVE_PATH].contains(&policy_relative)
        {
            run_ids.insert(run_id.to_owned());
        }
    }
    let mut run_ids = run_ids.into_iter();
    match (run_ids.next(), run_ids.next()) {
        (Some(run_id), None) => Some(run_id),
        _ => None,
    }
}

/// `_reap_roots`: SIGTERM to every process of the runners' trees, a wait, SIGKILL to the
/// survivors, a last wait. Returns how many processes were collected.
fn reap_roots(roots: &[u32], waits: RunnerWaits) -> usize {
    let mut seen: BTreeMap<u32, Seen> = BTreeMap::new();
    for &root in roots {
        for pid in table::children_recursive(root)
            .unwrap_or_default()
            .into_iter()
            .chain([root])
        {
            if !seen.contains_key(&pid)
                && let Some(process) = Seen::observe(pid)
            {
                seen.insert(pid, process);
            }
        }
    }
    let processes: Vec<Seen> = seen.into_values().collect();
    for process in &processes {
        process.signal(libc::SIGTERM);
    }
    let alive = wait_gone(&processes, waits.terminate);
    for process in &alive {
        process.signal(libc::SIGKILL);
    }
    if !alive.is_empty() {
        wait_gone(&alive, waits.kill);
    }
    processes.len()
}

/// `psutil.wait_procs`: polls until every process is gone or `timeout` passes, and
/// returns the ones still running.
fn wait_gone(processes: &[Seen], timeout: Duration) -> Vec<Seen> {
    let deadline = Instant::now() + timeout;
    loop {
        let alive: Vec<Seen> = processes
            .iter()
            .copied()
            .filter(|process| process.running())
            .collect();
        if alive.is_empty() || Instant::now() >= deadline {
            return alive;
        }
        sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}
