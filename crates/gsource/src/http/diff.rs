//! Dormant diff read for a checkout selected by admission.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use gobby_core::git_child::{GitChildError, GitOutput, run_git_in_c_locale};
use serde_json::{Value, json};

/// Return the three-dot diff for refs in the admitted checkout.
pub async fn get_diff(
    checkout: Option<&Path>,
    base: Option<&str>,
    head: Option<&str>,
) -> (StatusCode, Value) {
    diff_with_git(checkout, base, head, run_git_in_c_locale).await
}

async fn diff_with_git(
    _checkout: Option<&Path>,
    _base: Option<&str>,
    _head: Option<&str>,
    _git: impl FnMut(&Path, &[OsString], Duration) -> Result<GitOutput, GitChildError> + Send + 'static,
) -> (StatusCode, Value) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": "native diff unavailable"}),
    )
}

#[cfg(test)]
mod tests;
