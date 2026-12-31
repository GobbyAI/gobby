//! Ports `srt_process_cleanup.py`: find the SRT runner processes of a run and end
//! their process trees.
//!
//! Both runner path prefixes come from the passed Gobby home only. Python also matches
//! the process-global managed root; that is deliberately not ported, so a caller (or a
//! test) can never reach runners of another home.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    thread::sleep,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use gobby_core::process_identity::table;
use uuid::Uuid;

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
    let Ok(run_id) = Uuid::parse_str(run_id) else {
        return 0;
    };
    discover_runners(gobby_home)
        .0
        .remove(&run_id)
        .map_or(0, |roots| reap_roots(&roots, waits))
}

/// The runners one [`discover_runners`] found, by run.
pub struct Runners(BTreeMap<Uuid, Vec<Seen>>);

impl Runners {
    /// Only the runners that started before `boot`. A later one belongs to this daemon: a live
    /// web chat has a runner and no run row.
    #[must_use]
    pub fn started_before(mut self, boot: SystemTime) -> Self {
        let boot = boot
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |since| since.as_secs_f64());
        self.0.retain(|_, seen| {
            seen.retain(|process| process.started < boot);
            !seen.is_empty()
        });
        self
    }
}

/// `reap_orphaned_srt_runner_process_trees`: ends the trees of `runners` whose run is not in
/// `active_run_ids`, returning how many processes it signalled. The caller reads the active
/// runs after it discovered the runners: a run spawned in between is then in neither set, or
/// in the active one.
///
/// Python waits for each run in turn. Here all of them share one `waits`, because the caller
/// holds the deployment fence meanwhile.
pub fn reap_orphaned_runner_trees(
    runners: Runners,
    active_run_ids: &BTreeSet<Uuid>,
    waits: RunnerWaits,
) -> usize {
    let orphans: Vec<Seen> = runners
        .0
        .into_iter()
        .filter(|(run_id, _)| !active_run_ids.contains(run_id))
        .flat_map(|(_, roots)| roots)
        .collect();
    reap_roots(&orphans, waits)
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

/// `_discover_runner_roots`: the runners under `gobby_home` that this user owns, by the run
/// their argv names.
pub fn discover_runners(gobby_home: &Path) -> Runners {
    let roots = [
        gobby_home.join("run").join("sandbox"),
        managed_execution_root(gobby_home),
    ];
    // SAFETY: geteuid takes nothing and cannot fail.
    let user = unsafe { libc::geteuid() };
    let mut runners: BTreeMap<Uuid, Vec<Seen>> = BTreeMap::new();
    for pid in table::process_ids().unwrap_or_default() {
        // The start time comes first, so a pid reused since then no longer matches it.
        let Some(process) = Seen::observe(pid) else {
            continue;
        };
        let Some(argv) = table::cmdline(pid) else {
            continue;
        };
        if let Some(run_id) = run_id_from_cmdline(&argv, &roots)
            && table::effective_uid(pid) == Some(user)
        {
            runners.entry(run_id).or_default().push(process);
        }
    }
    Runners(runners)
}

/// The run whose settings or violation log `path` is under `root`, compared by path
/// component. The run folder's name must be a run id as Gobby writes it.
fn run_id_from_policy_path(path: &Path, root: &Path) -> Option<Uuid> {
    let relative = path.strip_prefix(root).ok()?;
    let mut components = relative.components();
    let name = components.next()?.as_os_str().to_str()?;
    let run_id = Uuid::parse_str(name).ok()?;
    let policy = components.as_path();
    (run_id.to_string() == name
        && [SRT_SETTINGS_RELATIVE_PATH, SRT_VIOLATIONS_RELATIVE_PATH]
            .iter()
            .any(|known| policy == Path::new(known)))
    .then_some(run_id)
}

/// `_run_id_from_cmdline`: the one run whose settings or violation log a `runner.mjs`
/// argv names under either root, or `None` for no run or more than one.
fn run_id_from_cmdline(argv: &[String], roots: &[PathBuf; 2]) -> Option<Uuid> {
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
        run_ids.extend(
            roots
                .iter()
                .find_map(|root| run_id_from_policy_path(Path::new(policy_path), root)),
        );
    }
    let mut run_ids = run_ids.into_iter();
    match (run_ids.next(), run_ids.next()) {
        (Some(run_id), None) => Some(run_id),
        _ => None,
    }
}

/// `_reap_roots`: SIGTERM to every process of the runners' trees, a wait, SIGKILL to the
/// survivors, a last wait. Returns how many processes were collected.
fn reap_roots(roots: &[Seen], waits: RunnerWaits) -> usize {
    let mut seen: BTreeMap<u32, Seen> = BTreeMap::new();
    for &root in roots {
        // A pid that no longer is the runner discovered says nothing about its children.
        if !root.running() {
            continue;
        }
        seen.insert(root.pid, root);
        for pid in table::children_recursive(root.pid).unwrap_or_default() {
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
