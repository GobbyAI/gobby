//! The Rust-mode teardown bounds: T1 to T4 of a committed stop.

use tokio::time::{Duration, Instant};

use super::BackendSupervisor;

impl BackendSupervisor {
    /// When a teardown phase that starts now and is allocated `allocation` ends: None without a
    /// committed stop, whose teardown is unbounded.
    pub(crate) fn teardown_end(&self, _allocation: Duration) -> Option<Instant> {
        None
    }
}
