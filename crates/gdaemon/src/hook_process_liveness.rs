//! Whether a recorded CLI process is provably gone, for the native CLI claim.
//!
//! A missing pid is gone, and so is a pid whose process started at another time: the pid
//! was reused. A process that cannot be inspected, or a record with no start time, is
//! alive, so nothing is ever taken from a CLI that may still run.

use gobby_ingress::sessions::cli_claim::ProcessLiveness;

use crate::front_door::peer_identity::{ProcessTable, SystemTable};

/// The host's process liveness, read through the peer-identity process table.
pub struct SystemLiveness;

impl ProcessLiveness for SystemLiveness {
    fn is_dead(&self, pid: u32, create_time: Option<f64>) -> bool {
        dead(&SystemTable, exists, pid, create_time)
    }
}

/// Whether `pid`, recorded as started at `create_time`, is gone, by `table`'s start reads
/// and `present`'s existence probe.
///
/// A readable start is the same process when it is within a second of the record, as
/// `create_time_matches` judges; a record that is not a finite time proves nothing. An
/// unreadable start is gone only when `present` finds no such pid at all.
fn dead(
    table: &dyn ProcessTable,
    present: fn(u32) -> bool,
    pid: u32,
    create_time: Option<f64>,
) -> bool {
    match table.start(pid) {
        Some(start) => create_time.is_some_and(|recorded| {
            recorded.is_finite() && (start.legacy_seconds() - recorded).abs() >= 1.0
        }),
        None => !present(pid),
    }
}

/// Whether a process with `pid` exists, readable or not. Signal 0 delivers nothing: it
/// only checks the pid, so a process of another user still exists. Pid 0 is the kernel,
/// and a pid past the signed range names no process.
#[cfg(unix)]
fn exists(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: kill takes plain integers; `pid` is positive, so it names one process, and
    // signal 0 sends nothing to it.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Whether a process with `pid` exists. Without a probe, every pid may still run.
#[cfg(not(unix))]
fn exists(_pid: u32) -> bool {
    true
}

#[cfg(test)]
mod tests;
