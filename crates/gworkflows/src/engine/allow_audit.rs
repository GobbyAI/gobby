//! Completion adapter for a pass's allow audit records.

use std::io;

use super::driver::DriverOutcome;

/// Return the completed pass while the allow-audit sink is unbound.
pub fn complete(
    outcome: DriverOutcome,
    _timestamp: &str,
    _write: impl FnMut(String) -> io::Result<()>,
) -> DriverOutcome {
    outcome
}
