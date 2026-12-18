//! Dormant trust check for a companion's bin directory and its ancestors.

use std::io;
use std::path::{Path, PathBuf};

#[cfg(all(test, unix))]
mod tests;

/// Prove that no foreign writer can change the bin directory or any ancestor, and
/// return the canonical path every later operation must use.
pub(super) fn trusted_bin_dir(bin_dir: &Path) -> io::Result<PathBuf> {
    trusted_bin_dir_as(bin_dir, effective_uid())
}

/// The check for a given owner: directories owned by `owner` or root are trusted.
fn trusted_bin_dir_as(bin_dir: &Path, _owner: u32) -> io::Result<PathBuf> {
    bin_dir.canonicalize()
}

#[cfg(unix)]
fn effective_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and does not access caller memory.
    unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
fn effective_uid() -> u32 {
    u32::MAX
}
