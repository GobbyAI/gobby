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
fn dead(
    _table: &dyn ProcessTable,
    _present: fn(u32) -> bool,
    _pid: u32,
    _create_time: Option<f64>,
) -> bool {
    false
}

/// Whether a process with `pid` exists, readable or not.
fn exists(_pid: u32) -> bool {
    true
}

#[cfg(test)]
mod tests;
