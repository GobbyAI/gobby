//! Dormant merge lifecycle and verification policy.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use gobby_core::git_child::{GitChildError, GitOutput};
use gobby_core::postgres_pool::Pool;
use gobby_core::project_metadata::MetadataRefusal;
use serde_json::{Value, json};

#[cfg(test)]
mod tests;

/// Read the resolution and reconcile conflict rows for its authorized checkout.
pub async fn merge_status(
    _pool: &Pool,
    _root: &Path,
    _resolution_id: &str,
    _include_content: bool,
) -> Value {
    json!({"success": false, "error": "Merge status unavailable"})
}

/// Abort the authorized checkout's merge and delete its retained resolution.
pub async fn merge_abort(_pool: &Pool, _root: &Path, _resolution_id: &str) -> Value {
    json!({"success": false, "error": "Merge abort unavailable"})
}

/// Why a Git verification command could not be run.
#[derive(Debug, PartialEq, Eq)]
pub enum GitVerificationError {
    /// The command is outside the read-only Git verification scope.
    RefusedCommand,
    /// The Projects guard could not establish a committed policy view.
    Metadata(MetadataRefusal),
    /// The shared runner could not finish the command.
    Child(GitChildError),
}

/// Run an allowed Git verification command in the authorized checkout.
pub fn verify_git(
    root: &Path,
    args: &[OsString],
    timeout: Duration,
) -> Result<GitOutput, GitVerificationError> {
    verify_git_with(root, args, timeout, gobby_core::git_child::run_git)
}

fn verify_git_with(
    _root: &Path,
    _args: &[OsString],
    _timeout: Duration,
    _run: impl FnOnce(&Path, &[OsString], Option<&[u8]>, Duration) -> Result<GitOutput, GitChildError>,
) -> Result<GitOutput, GitVerificationError> {
    Err(GitVerificationError::RefusedCommand)
}
