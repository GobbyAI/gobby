//! Dormant branch commit listing for a checkout selected by admission.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use gobby_core::git_child::{GitChildError, GitOutput, run_git};
use serde_json::{Value, json};

/// Return the HTTP status and body for the selected checkout's branch history.
pub async fn list_branch_commits(
    checkout: Option<&Path>,
    branch: &str,
    limit: Option<&str>,
) -> (StatusCode, Value) {
    list_with_git(checkout, branch, limit, |root, args, timeout| {
        run_git(root, args, None, timeout)
    })
    .await
}

async fn list_with_git(
    _checkout: Option<&Path>,
    _branch: &str,
    _limit: Option<&str>,
    _git: impl FnOnce(&Path, &[OsString], Duration) -> Result<GitOutput, GitChildError> + Send + 'static,
) -> (StatusCode, Value) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": "native branch commit listing unavailable"}),
    )
}

#[cfg(test)]
mod tests;
