//! Dormant branch listing for a checkout selected by admission.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use gobby_core::git_child::{GitChildError, GitOutput, run_git};
use serde_json::{Value, json};
use uuid::Uuid;

/// List branches in the admitted checkout with worktree IDs from trusted project state.
pub async fn list_branches(
    checkout: Option<&Path>,
    worktree_ids: &HashMap<String, Uuid>,
) -> (StatusCode, Value) {
    list_with_git(checkout, worktree_ids, |root, args, timeout| {
        run_git(root, args, None, timeout)
    })
    .await
}

async fn list_with_git(
    _checkout: Option<&Path>,
    _worktree_ids: &HashMap<String, Uuid>,
    _git: impl FnMut(&Path, &[OsString], Duration) -> Result<GitOutput, GitChildError> + Send + 'static,
) -> (StatusCode, Value) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": "native branch listing unavailable"}),
    )
}

#[cfg(test)]
mod tests;
