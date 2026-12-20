//! Whether a hook's sender runs inside a terminal seat's recorded CLI process.
//!
//! A SessionEnd may retire a live terminal seat only when its sender descends from the seat's
//! CLI. This mirrors `hook_sender_belongs_to_seat` in the Python hook tooling: it walks from the
//! sender through its parents to the seat's pid, comparing start times within one second.

use super::ProcessInfo;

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
pub fn process_descends_from_with(
    _sender: u32,
    _sender_start: Option<f64>,
    _seat: u32,
    _seat_start: f64,
    _info: impl Fn(u32) -> Option<ProcessInfo>,
    _start: impl Fn(u32) -> Option<f64>,
) -> bool {
    false
}

#[cfg(test)]
#[path = "seat_tests.rs"]
mod tests;
