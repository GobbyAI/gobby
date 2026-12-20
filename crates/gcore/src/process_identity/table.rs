//! What the operating system's process table says about one pid.
//!
//! A stored pid can be recycled, so a caller that means to signal one first compares
//! its start time, command line and working directory with what it recorded.

use std::collections::BTreeSet;
use std::path::PathBuf;

use super::ProcessBirthIdentity;

#[cfg_attr(target_os = "macos", path = "table/macos.rs")]
#[cfg_attr(target_os = "linux", path = "table/linux.rs")]
#[cfg_attr(windows, path = "table/windows.rs")]
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    path = "table/unsupported.rs"
)]
mod platform;

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
#[path = "process_facts_tests.rs"]
mod process_facts_tests;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "terminal_tests.rs"]
mod terminal_tests;

/// Complete observations of a single live process.
pub struct ProcessFacts {
    pub birth: ProcessBirthIdentity,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub parent_pid: u32,
}

/// Read complete facts for `pid`, or return `None` if any fact cannot be verified.
pub fn process_facts(pid: u32) -> Option<ProcessFacts> {
    platform::process_facts(pid)
}

/// Whether another process holds one environment variable at an expected value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvironmentMatch {
    /// The variable is set to the expected value.
    Match,
    /// The environment was read whole, and the variable is unset or has another value.
    Different,
    /// The process table holds no live process under the pid.
    Gone,
    /// The environment was withheld, empty, cut short or refused, or the pid changed hands
    /// while it was read. This says nothing about the variable.
    Unreadable,
}

/// Compare `pid`'s environment variable `name` with `expected`. The answer never carries a
/// value, so no caller can use it to read another process's secrets.
pub fn environment_match(pid: u32, name: &str, expected: &str) -> EnvironmentMatch {
    let before = start_time(pid);
    let read = platform::environment_match(pid, name, expected);
    settled_match(before, read, start_time(pid), is_alive(pid))
}

/// The answer once the process table has spoken: a process that is not alive is gone, and a
/// read counts only when the same process held the pid before and after it.
pub(super) fn settled_match(
    before: Option<f64>,
    read: EnvironmentMatch,
    after: Option<f64>,
    alive: bool,
) -> EnvironmentMatch {
    if !alive {
        EnvironmentMatch::Gone
    } else if before.is_some() && before == after {
        read
    } else {
        EnvironmentMatch::Unreadable
    }
}

/// List candidate process IDs. Inclusion alone supplies no ownership proof.
pub fn process_ids() -> Option<Vec<u32>> {
    platform::process_ids()
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn collect_process_facts(
    pid: u32,
    parent_of: impl FnOnce(u32) -> Option<u32>,
) -> Option<ProcessFacts> {
    let birth = super::process_birth_identity(pid)?;
    let parent_pid = parent_of(pid)?;
    let argv = cmdline(pid)?;
    let cwd = cwd(pid)?;
    if argv.is_empty() || cwd.as_os_str().is_empty() || super::process_birth_identity(pid)? != birth
    {
        return None;
    }
    Some(ProcessFacts {
        birth,
        argv,
        cwd,
        parent_pid,
    })
}

/// When `pid` started, in seconds since the Unix epoch, or `None` when it cannot be read.
pub fn start_time(pid: u32) -> Option<f64> {
    platform::start_time(pid)
}

/// The argument vector of `pid`, or `None` when it cannot be read, as for a zombie.
pub fn cmdline(pid: u32) -> Option<Vec<String>> {
    platform::cmdline(pid)
}

/// The working directory of `pid`, or `None` when it cannot be read, as for a zombie.
pub fn cwd(pid: u32) -> Option<PathBuf> {
    platform::cwd(pid)
}

/// Every descendant of `pid`, or `None` when `pid` itself cannot be read.
pub fn children_recursive(pid: u32) -> Option<Vec<u32>> {
    start_time(pid)?;
    Some(descendants(pid, &platform::parents()?, start_time))
}

/// The process group and controlling terminal the kernel reports for one process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalFacts {
    /// The process group `pid` belongs to.
    pub pgid: u32,
    /// The foreground process group of its controlling terminal, or `None` when it has none.
    pub foreground_group: Option<u32>,
    /// The controlling terminal's device path, such as `/dev/ttys012`, or `None`.
    pub tty: Option<String>,
}

/// The group and terminal facts of `pid`, or `None` when they cannot be read.
pub fn terminal_facts(_pid: u32) -> Option<TerminalFacts> {
    None
}

/// Whether `pid` is running. A zombie is not.
pub fn is_alive(pid: u32) -> bool {
    platform::is_alive(pid)
}

/// The pids with a TCP socket listening on `port`, on any address, in ascending order. A
/// process whose sockets cannot be read is left out.
pub fn listening_on(port: u16) -> Vec<u32> {
    let mut pids = platform::listening_on(port).unwrap_or_default();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// The descendants of `root` in `parents`, a list of `(pid, parent pid)`.
///
/// A process that started before `root` got its parent's pid by recycling, so it is
/// left out with everything below it, as is one whose start time cannot be read.
pub(super) fn descendants(
    root: u32,
    parents: &[(u32, u32)],
    started_at: impl Fn(u32) -> Option<f64>,
) -> Vec<u32> {
    let Some(root_started) = started_at(root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    // A pid recycled while the table was read can close a cycle.
    let mut seen = BTreeSet::from([root]);
    let mut unvisited = vec![root];
    while let Some(parent) = unvisited.pop() {
        for &(pid, _) in parents.iter().filter(|(_, above)| *above == parent) {
            if started_at(pid).is_some_and(|started| started >= root_started) && seen.insert(pid) {
                found.push(pid);
                unvisited.push(pid);
            }
        }
    }
    found
}

/// The boot time in a `/proc/stat` text, in seconds since the Unix epoch.
#[cfg(any(target_os = "linux", test))]
pub(super) fn linux_boot_time(system_stat: &str) -> Option<f64> {
    system_stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()
}

/// The start time in a `/proc/<pid>/stat` text, given the boot time in seconds since the
/// Unix epoch and the number of clock ticks per second.
#[cfg(any(target_os = "linux", test))]
pub(super) fn linux_start_time(stat: &str, boot: f64, ticks_per_second: u32) -> Option<f64> {
    let (_, fields) = stat.rsplit_once(')')?;
    let ticks: f64 = fields.split_whitespace().nth(19)?.parse().ok()?;
    Some(boot + ticks / f64::from(ticks_per_second))
}

/// A Windows `FILETIME`, in 100 ns steps since 1601, as seconds since the Unix epoch.
#[cfg(any(windows, test))]
pub(super) fn filetime_seconds(filetime: u64) -> f64 {
    const FROM_1601_TO_1970: f64 = 11_644_473_600.0;
    filetime as f64 / 1e7 - FROM_1601_TO_1970
}
