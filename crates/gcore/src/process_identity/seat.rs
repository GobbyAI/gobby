//! Whether a hook's sender runs inside a terminal seat's recorded CLI process.
//!
//! A SessionEnd may retire a live terminal seat only when its sender descends from the seat's
//! CLI. This mirrors `hook_sender_belongs_to_seat` in the Python hook tooling: it walks from the
//! sender through its parents to the seat's pid, comparing start times within one second.

use std::collections::HashSet;

use super::{CODEX, ProcessInfo, is_codex_shared_host};

/// Whether `sender` is the process recorded as `seat`, or one of its descendants.
///
/// `sender_start` is the sender's recorded start time, when one was recorded; `seat_start`
/// is the seat's. Both are seconds since the Unix epoch.
pub fn process_descends_from(
    sender: u32,
    sender_start: Option<f64>,
    seat: u32,
    seat_start: f64,
) -> bool {
    process_descends_from_with(
        sender,
        sender_start,
        seat,
        seat_start,
        super::process_info,
        super::table::start_time,
    )
}

/// [`process_descends_from`], reading each process through `info` and each start time through
/// `start`.
///
/// Anything unreadable refuses: a process, its start time or its parent; a pid seen twice; a
/// pid whose start time changed between reads, or whose parent started after it (either is a
/// reused pid); a Codex shared host, or a `codex` whose arguments read empty or not at all.
pub fn process_descends_from_with(
    sender: u32,
    sender_start: Option<f64>,
    seat: u32,
    seat_start: f64,
    info: impl Fn(u32) -> Option<ProcessInfo>,
    start: impl Fn(u32) -> Option<f64>,
) -> bool {
    if !seat_start.is_finite() {
        return false;
    }
    let Some(mut started) = start(sender) else {
        return false;
    };
    if sender_start.is_some_and(|recorded| !within_a_second(started, recorded)) {
        return false;
    }
    let mut pid = sender;
    let mut visited = HashSet::new();
    loop {
        if !visited.insert(pid) {
            return false;
        }
        let Some(process) = info(pid) else {
            return false;
        };
        if start(pid) != Some(started) {
            return false;
        }
        let unprovable_codex =
            process.name == CODEX && process.argv.as_ref().is_none_or(Vec::is_empty);
        if is_codex_shared_host(&process) || unprovable_codex {
            return false;
        }
        if pid == seat {
            return within_a_second(started, seat_start);
        }
        let Some(parent) = process.parent else {
            return false;
        };
        let Some(parent_started) = start(parent) else {
            return false;
        };
        if parent_started > started {
            return false;
        }
        pid = parent;
        started = parent_started;
    }
}

/// Start times match within one second, as Python compares them.
fn within_a_second(read: f64, recorded: f64) -> bool {
    (read - recorded).abs() < 1.0
}

#[cfg(test)]
#[path = "seat_tests.rs"]
mod tests;
