//! What the operating system's process table says about one pid.
//!
//! A stored pid can be recycled, so a caller that means to signal one first compares
//! its start time, command line and working directory with what it recorded.

use std::path::PathBuf;

/// When `pid` started, in seconds since the Unix epoch, or `None` when it cannot be read.
pub fn start_time(_pid: u32) -> Option<f64> {
    None
}

/// The argument vector of `pid`, or `None` when it cannot be read, as for a zombie.
pub fn cmdline(_pid: u32) -> Option<Vec<String>> {
    None
}

/// The working directory of `pid`, or `None` when it cannot be read, as for a zombie.
pub fn cwd(_pid: u32) -> Option<PathBuf> {
    None
}

/// Every descendant of `pid`, or `None` when `pid` itself cannot be read.
pub fn children_recursive(_pid: u32) -> Option<Vec<u32>> {
    None
}

/// Whether `pid` is running. A zombie is not.
pub fn is_alive(_pid: u32) -> bool {
    true
}

/// The descendants of `root` in `parents`, a list of `(pid, parent pid)`.
///
/// A process that started before `root` got its parent's pid by recycling, so it is
/// left out with everything below it, as is one whose start time cannot be read.
#[cfg(test)]
pub(super) fn descendants(
    _root: u32,
    _parents: &[(u32, u32)],
    _started_at: impl Fn(u32) -> Option<f64>,
) -> Vec<u32> {
    Vec::new()
}

/// The start time in a `/proc/<pid>/stat` text, given the `/proc/stat` text that holds
/// the boot time and the number of clock ticks per second.
#[cfg(test)]
pub(super) fn linux_start_time(
    _stat: &str,
    _system_stat: &str,
    _ticks_per_second: u32,
) -> Option<f64> {
    None
}

/// A Windows `FILETIME`, in 100 ns steps since 1601, as seconds since the Unix epoch.
#[cfg(test)]
pub(super) fn filetime_seconds(_filetime: u64) -> f64 {
    0.0
}
