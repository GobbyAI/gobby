//! Dormant per-machine cleanup of temporary launch prompt files.

use std::path::Path;
use std::time::SystemTime;

/// Sweep the supplied prompt directory and return the number of entries removed.
pub fn sweep_prompt_files(_prompt_dir: &Path, _now: SystemTime) -> usize {
    0
}

#[cfg(test)]
mod tests;
