//! Best-effort native process usage and stable file identity.

use std::path::Path;

/// Current process measurements. Unavailable measurements are `None`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProcessUsage {
    pub rss_bytes: Option<u64>,
    pub open_fds: Option<u64>,
}

/// Sample the current process without logging or retaining native handles.
pub fn process_usage() -> ProcessUsage {
    ProcessUsage::default()
}

/// Return the filesystem and file identifiers, if available.
pub fn file_identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
#[path = "host_usage/tests.rs"]
mod tests;
