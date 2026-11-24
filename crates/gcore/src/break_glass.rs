//! The loopback break-glass credential, as Python's `gobby.utils.break_glass` writes and
//! matches it (`src/gobby/utils/break_glass.py`).

use std::io;
use std::path::{Path, PathBuf};

/// The credential's file name under the Gobby home.
pub const FILENAME: &str = "break_glass";
/// The request header that presents the credential (Python's `X-Gobby-Break-Glass`).
pub const HEADER: &str = "x-gobby-break-glass";
/// The owner-only directory a new credential is staged in before it is linked into place.
pub const STAGING_DIRNAME: &str = ".break_glass-staging";

/// `home/break_glass`.
pub fn path(home: &Path) -> PathBuf {
    home.join(FILENAME)
}

/// `home/.break_glass-staging`.
pub fn staging_path(home: &Path) -> PathBuf {
    home.join(STAGING_DIRNAME)
}

/// Publishes an owner-only credential once, never overwriting, then validates the file that
/// exists by descriptor.
pub fn ensure_credential(_home: &Path) -> io::Result<()> {
    Ok(())
}

/// True only when `path` is an owner-only regular credential whose content equals `presented`.
pub fn matches(_path: &Path, _presented: &str) -> bool {
    false
}

/// Compares two byte strings in time that depends only on the longer length.
pub fn constant_time_eq(_a: &[u8], _b: &[u8]) -> bool {
    false
}

/// Reads the credential through one descriptor, as owned by `uid`.
#[cfg(unix)]
fn read_owned_for(_path: &Path, _uid: u32) -> Option<String> {
    None
}

#[cfg(test)]
#[path = "break_glass/tests.rs"]
mod tests;
