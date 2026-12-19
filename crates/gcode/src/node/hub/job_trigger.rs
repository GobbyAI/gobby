//! The hub's edit-trigger run: indexes the files an edit notified, in process, as
//! `gcode index --project <root> --files=… --skip-if-locked` indexes them for the
//! trigger in src/gobby/code_index/trigger.py (`_flush`). The state machine that batches
//! and retries lives in gobby-codeindex (`jobs::trigger`), which calls this per batch.
//!
//! Identity comes from the root's own markers, as that child resolves it: a project id,
//! or an isolated overlay's id with its parent. Locks are the per-file advisory locks a
//! `--files` run takes, with the brief index-flush wait, so a file another run holds comes
//! back busy instead of blocking the batch.

use std::fmt;
use std::path::{Path, PathBuf};

/// Why a batch indexed nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerError {
    /// The checkout fence refused the root: `checkout_required` or `checkout_mismatch`.
    /// The trigger suspends the root until its markers or files change.
    Checkout(String),
    /// Any other failure. The trigger retries the batch with backoff.
    Failed(String),
}

impl fmt::Display for TriggerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Checkout(code) => write!(f, "checkout refused: {code}"),
            Self::Failed(message) => write!(f, "index failed: {message}"),
        }
    }
}

impl std::error::Error for TriggerError {}

/// Indexes `files`, each relative to `root`, for `hub_machine`, and returns the ones
/// another run's lock kept busy. With every file busy it indexes nothing and returns
/// them all. Projections are left to the sync job.
pub fn index_files(
    _database_url: &str,
    _hub_machine: &str,
    _root: &Path,
    _files: &[PathBuf],
) -> Result<Vec<PathBuf>, TriggerError> {
    Err(TriggerError::Failed(
        "edit trigger run is not ported yet".to_string(),
    ))
}

/// The overlay id the root's isolation marker gives it, or `None` for a root that is not
/// an isolated overlay or has no readable identity. The trigger keeps it in a suspended
/// root's snapshot, as Python's `overlay_project_id_for_root` does.
pub fn overlay_project_id(_root: &Path) -> Option<String> {
    None
}

#[cfg(all(test, gcode_postgres_tests))]
mod tests;
