//! The singleton identity a caller must prove before committing a checked stop.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[cfg(test)]
mod tests;

/// A daemon process and the singleton generation it owns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckedDaemonIdentity {
    pub pid: u32,
    pub boot_id: String,
    pub generation: String,
    pub birth_time_bits: u64,
}

/// Reads a daemon identity suitable for checked shutdown.
pub fn read_checked_daemon(_pid_file: &Path) -> io::Result<Option<CheckedDaemonIdentity>> {
    Ok(None)
}
