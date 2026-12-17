//! Dormant local source-control status for a checkout selected by admission.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use gobby_core::git_child::{GitChildError, GitOutput, run_git_in_c_locale};
use serde_json::{Value, json};

/// Return local Git metadata and counts supplied by trusted project state.
pub async fn get_local_status(
    checkout: Option<&Path>,
    worktree_count: usize,
    clone_count: usize,
) -> (StatusCode, Value) {
    status_with_git(checkout, worktree_count, clone_count, run_git_in_c_locale).await
}

async fn status_with_git(
    _checkout: Option<&Path>,
    _worktree_count: usize,
    _clone_count: usize,
    _git: impl FnOnce(&Path, &[OsString], Duration) -> Result<GitOutput, GitChildError> + Send + 'static,
) -> (StatusCode, Value) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": "native local source status unavailable"}),
    )
}

#[cfg(test)]
mod tests;
