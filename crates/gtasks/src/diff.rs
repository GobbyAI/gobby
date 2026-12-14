//! Lossless byte paging of a task's linked-commit diff.
//!
//! Ports `get_task_diff_page_async` (`tasks/diff_paging.py:43-158,719-916`,
//! `tasks/diff_manifest.py`) and the `get_task_diff` tool body
//! (`mcp_proxy/tools/task_commits.py:113-133,407-458`).

#[cfg(test)]
pub(crate) mod net_patch;
mod stream;
mod views;

use std::path::Path;
use std::time::Duration;

use gobby_core::daemon_git::DaemonGit;
use serde_json::{Value, json};
use sha2::Digest as _;
use tokio_postgres::{Client, Error};

use crate::git::{CheckoutScope, resolve_task_repo_path};
pub(crate) use stream::python_repr;
use stream::{Repo, ViewSelection, Window};
use views::PageParts;

const MIN_LIMIT_BYTES: i64 = 4;
const MAX_LIMIT_BYTES: i64 = 30_000;
const MAX_COMMITS_LIMIT: i64 = 100;
const MAX_MANIFEST_LIMIT: i64 = 200;
const MAX_PAYLOAD_BYTES: usize = 64 * 1024;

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
            limit_bytes: MAX_LIMIT_BYTES,
            commits_offset: 0,
            commits_limit: MAX_COMMITS_LIMIT,
            manifest_offset: 0,
            manifest_limit: MAX_MANIFEST_LIMIT,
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
    fn new(code: &str, error: impl Into<String>, details: Option<Value>) -> Self {
        Self {
            error_code: code.to_owned(),
            error: error.into(),
            details,
        }
    }

    /// Python's `DiffPagingError.as_dict()`.
    pub fn as_json(&self) -> Value {
        let mut result = json!({
            "success": false,
            "error_code": self.error_code,
            "error": self.error,
        });
        if let Some(details) = &self.details {
            result["details"] = details.clone();
        }
        result
    }
}

/// `_validate_int` for one bounded argument.
fn bounded(name: &str, value: i64, minimum: i64, maximum: i64) -> Result<(), DiffError> {
    if (minimum..=maximum).contains(&value) {
        return Ok(());
    }
    Err(DiffError::new(
        "invalid_paging_argument",
        format!("{name} must be between {minimum} and {maximum}"),
        Some(json!({
            "parameter": name, "minimum": minimum, "maximum": maximum, "actual": value
        })),
    ))
}

/// `_validate_paging`.
fn validate(request: &DiffRequest) -> Result<(), DiffError> {
    bounded("offset_bytes", request.offset_bytes, 0, i64::MAX)?;
    bounded(
        "limit_bytes",
        request.limit_bytes,
        MIN_LIMIT_BYTES,
        MAX_LIMIT_BYTES,
    )?;
    bounded("commits_offset", request.commits_offset, 0, i64::MAX)?;
    bounded("commits_limit", request.commits_limit, 0, MAX_COMMITS_LIMIT)?;
    bounded("manifest_offset", request.manifest_offset, 0, i64::MAX)?;
    bounded(
        "manifest_limit",
        request.manifest_limit,
        0,
        MAX_MANIFEST_LIMIT,
    )
}

/// `_task_commits`: linked commits in order without repeats, else the close commit.
fn task_commits(commits: &Value, closed_commit: Option<&str>) -> Vec<String> {
    let mut values: Vec<String> = match commits {
        Value::Array(items) if !items.is_empty() => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect(),
        _ => closed_commit
            .filter(|sha| !sha.is_empty())
            .map(str::to_owned)
            .into_iter()
            .collect(),
    };
    let mut seen = std::collections::HashSet::new();
    values.retain(|value| seen.insert(value.clone()));
    values
}

/// Page the diff of `linked` commits in the checkout at `cwd`.
pub async fn task_diff_page(
    git: &DaemonGit,
    cwd: &Path,
    linked: &[String],
    request: &DiffRequest,
) -> Result<Value, DiffError> {
    validate(request)?;
    let linked = task_commits(&json!(linked), None);
    let repo = Repo {
        git,
        cwd,
        timeout: request.git_timeout,
    };
    let commits = stream::canonicalize(&repo, &linked).await?;
    let mut selected: Option<String> = None;
    if let Some(commit) = &request.commit {
        let requested = stream::canonicalize(&repo, std::slice::from_ref(commit))
            .await?
            .remove(0);
        if !commits.contains(&requested) {
            return Err(DiffError::new(
                "commit_not_linked",
                "commit is not linked to the task",
                None,
            ));
        }
        selected = Some(requested);
    }
    let merge_views = stream::merge_views(&repo, &commits).await?;
    let manifest = stream::manifest_page(
        &repo,
        &commits,
        &merge_views,
        request.manifest_offset,
        request.manifest_limit,
        request.path_selector.as_deref(),
    )
    .await?;
    let mut raw_path = None;
    if request.path_selector.is_some() {
        let Some((commit, path)) = manifest.matched.clone() else {
            return Err(DiffError::new(
                "path_not_in_manifest",
                "path_selector is not present in the linked-commit manifest",
                None,
            ));
        };
        if selected
            .as_ref()
            .is_some_and(|selected| *selected != commit)
        {
            return Err(DiffError::new(
                "path_not_in_manifest",
                "path_selector does not belong to the requested commit",
                None,
            ));
        }
        selected = Some(commit);
        raw_path = Some(path);
    }
    let view_kind = if request.path_selector.is_some() {
        "path_diff"
    } else if request.commit.is_some() {
        "commit_diff"
    } else {
        "task_diff"
    };

    let mut snapshot = views::snapshot_hasher(&commits, request.include_uncommitted);
    let mut window = Window::new(request.offset_bytes, request.limit_bytes);
    let selection = ViewSelection {
        commits: &commits,
        views: &merge_views,
        selected_commit: selected.as_deref(),
        raw_path: raw_path.as_deref(),
        include_uncommitted: request.include_uncommitted,
    };
    stream::stream_diff_view(&repo, &selection, &mut window, &mut snapshot).await?;
    let snapshot_hash = views::hex(&snapshot.finalize());
    let view_hash = views::view_hash(
        &snapshot_hash,
        view_kind,
        selected.as_deref(),
        request.path_selector.as_deref(),
        request.include_uncommitted,
    );
    validate_tokens(request, &snapshot_hash, &view_hash)?;

    let start = usize::try_from(request.commits_offset)
        .unwrap_or(usize::MAX)
        .min(commits.len());
    let end = start
        .saturating_add(usize::try_from(request.commits_limit).unwrap_or(0))
        .min(commits.len());
    PageParts {
        raw_content: &window.data,
        byte_start: request.offset_bytes,
        total_bytes: window.total,
        commit_candidates: &commits[start..end],
        commits_offset: request.commits_offset,
        commits_limit: request.commits_limit,
        commits_total: commits.len(),
        manifest_candidates: &manifest.items,
        manifest_offset: request.manifest_offset,
        manifest_limit: request.manifest_limit,
        manifest_total: manifest.total,
        snapshot_hash: &snapshot_hash,
        view_hash: &view_hash,
    }
    .fit(MAX_PAYLOAD_BYTES)
}

/// `_validate_tokens`.
fn validate_tokens(request: &DiffRequest, snapshot: &str, view: &str) -> Result<(), DiffError> {
    let nonzero =
        request.offset_bytes != 0 || request.commits_offset != 0 || request.manifest_offset != 0;
    let empty = |token: &Option<String>| token.as_deref().is_none_or(str::is_empty);
    if nonzero && (empty(&request.snapshot_hash) || empty(&request.view_hash)) {
        return Err(DiffError::new(
            "snapshot_required",
            "snapshot_hash and view_hash are required when any cursor is nonzero",
            None,
        ));
    }
    if request
        .snapshot_hash
        .as_deref()
        .is_some_and(|hash| hash != snapshot)
    {
        return Err(DiffError::new(
            "snapshot_changed",
            "the task diff snapshot changed between pages",
            None,
        ));
    }
    if request
        .view_hash
        .as_deref()
        .is_some_and(|hash| hash != view)
    {
        return Err(DiffError::new(
            "view_changed",
            "the paging cursor belongs to a different view",
            None,
        ));
    }
    Ok(())
}

/// Resolve the checkout for `scope`, then page the task's linked commits. A checkout
/// refusal returns `{"error": <message>}` without spawning Git.
pub async fn get_task_diff(
    client: &Client,
    git: &DaemonGit,
    scope: &CheckoutScope<'_>,
    request: &DiffRequest,
) -> Result<Value, Error> {
    let row = client
        .query_opt(
            "SELECT commits, closed_commit_sha FROM tasks WHERE id = $1::text::uuid",
            &[&scope.task_id],
        )
        .await?;
    let Some(row) = row else {
        return Ok(json!({"error": format!("Task {} not found", scope.task_id)}));
    };
    let cwd = match resolve_task_repo_path(client, scope).await? {
        Ok(cwd) => cwd,
        Err(refusal) => return Ok(json!({"error": refusal.to_string()})),
    };
    let commits: Option<Value> = row.try_get("commits")?;
    let closed: Option<String> = row.try_get("closed_commit_sha")?;
    let linked = task_commits(&commits.unwrap_or(Value::Null), closed.as_deref());
    Ok(match task_diff_page(git, &cwd, &linked, request).await {
        Ok(page) => page,
        Err(error) => error.as_json(),
    })
}
