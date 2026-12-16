//! Dormant merge lifecycle and verification policy.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gobby_core::git_child::GitOutput;
use gobby_core::postgres_pool::Pool;
use gobby_core::project_metadata::{self, MetadataRefusal};
use serde_json::{Value, json};

mod lifecycle;
pub use lifecycle::merge_status;

#[cfg(test)]
mod tests;

/// Start a deterministic merge for an admitted worktree.
pub async fn merge_start(
    _pool: &Pool,
    _root: &Path,
    _project_id: uuid::Uuid,
    _worktree_id: uuid::Uuid,
    _source_branch: &str,
    _target_branch: &str,
    _strategy: &str,
) -> Value {
    json!({"success": false, "error": "Merge start unavailable"})
}

/// Refuse mutation until the Git operation is bound to the resolution.
pub async fn merge_abort(_pool: &Pool, _root: &Path, _resolution_id: &str) -> Value {
    json!({"success": false, "error": "Merge abort unavailable"})
}

/// Why a Git verification command could not be run.
#[derive(Debug, PartialEq, Eq)]
pub enum GitVerificationError {
    /// The command is outside the read-only Git verification scope.
    RefusedCommand,
    /// The selected checkout has no safe Git root.
    RefusedCheckout,
    /// The Projects guard could not establish a committed policy view.
    Metadata(MetadataRefusal),
    /// Git configuration trust has yet to be established for execution.
    ExecutionUnavailable,
}

/// Check the dormant Git status policy without starting a process.
pub fn verify_git(
    root: &Path,
    args: &[OsString],
    timeout: Duration,
) -> Result<GitOutput, GitVerificationError> {
    match args {
        [status] if status == "status" => {}
        [status, format] if status == "status" && format == "--porcelain" => {}
        _ => return Err(GitVerificationError::RefusedCommand),
    }
    let started = Instant::now();
    let root = checked_git_root(root).ok_or(GitVerificationError::RefusedCheckout)?;
    let guard = match root.join(".gobby").symlink_metadata() {
        Ok(_) => Some(
            project_metadata::lock(&root, timeout.saturating_sub(started.elapsed()))
                .map_err(GitVerificationError::Metadata)?,
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => {
            return Err(GitVerificationError::Metadata(MetadataRefusal::Unreadable(
                error.kind(),
            )));
        }
    };
    if let Some(guard) = &guard {
        guard.read().map_err(GitVerificationError::Metadata)?;
    }
    Err(GitVerificationError::ExecutionUnavailable)
}

fn checked_git_root(root: &Path) -> Option<PathBuf> {
    let root = root.canonicalize().ok()?;
    let entry = root.join(".git").symlink_metadata().ok()?;
    (entry.is_file() || entry.is_dir()).then_some(root)
}
