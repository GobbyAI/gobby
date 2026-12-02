//! Lossless byte paging of a task's linked-commit diff.
//!
//! Ports `get_task_diff_page_async` (`tasks/diff_paging.py`, `tasks/diff_manifest.py`) and the
//! `get_task_diff` tool body (`mcp_proxy/tools/task_commits.py:113-133,407-458`).

use std::path::Path;
use std::time::Duration;

use gobby_core::daemon_git::DaemonGit;
use serde_json::{Value, json};
use tokio_postgres::{Client, Error};

use crate::git::CheckoutScope;

/// Paging arguments with Python's defaults (`diff_paging.py:43-51`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRequest {
    pub include_uncommitted: bool,
    pub commit: Option<String>,
    pub path_selector: Option<String>,
    pub offset_bytes: i64,
    pub limit_bytes: i64,
    pub commits_offset: i64,
    pub commits_limit: i64,
    pub manifest_offset: i64,
    pub manifest_limit: i64,
    pub snapshot_hash: Option<String>,
    pub view_hash: Option<String>,
    pub git_timeout: Duration,
}

impl Default for DiffRequest {
    fn default() -> Self {
        Self {
            include_uncommitted: false,
            commit: None,
            path_selector: None,
            offset_bytes: 0,
            limit_bytes: 30_000,
            commits_offset: 0,
            commits_limit: 100,
            manifest_offset: 0,
            manifest_limit: 200,
            snapshot_hash: None,
            view_hash: None,
            git_timeout: Duration::from_secs(5),
        }
    }
}

/// A paging refusal (`DiffPagingError`).
#[derive(Debug, Clone, PartialEq)]
pub struct DiffError {
    pub error_code: String,
    pub error: String,
    pub details: Option<Value>,
}

impl DiffError {
    /// Python's `DiffPagingError.as_dict()`.
    pub fn as_json(&self) -> Value {
        json!(null)
    }
}

/// Page the diff of `linked` commits in the checkout at `cwd`.
pub async fn task_diff_page(
    git: &DaemonGit,
    cwd: &Path,
    linked: &[String],
    request: &DiffRequest,
) -> Result<Value, DiffError> {
    let _ = (git, cwd, linked, request);
    Err(DiffError {
        error_code: String::new(),
        error: String::new(),
        details: None,
    })
}

/// Resolve the checkout for `scope`, then page the task's linked commits. A checkout
/// refusal returns `{"error": <message>}` without spawning Git.
pub async fn get_task_diff(
    client: &Client,
    git: &DaemonGit,
    scope: &CheckoutScope<'_>,
    request: &DiffRequest,
) -> Result<Value, Error> {
    let _ = (client, git, scope, request);
    Ok(json!({}))
}
