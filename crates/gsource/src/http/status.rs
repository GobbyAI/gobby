//! Dormant local source-control status for a checkout selected by admission.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use gobby_core::git_child::{GitChildError, GitExit, GitOutput, run_git_in_c_locale};
use serde_json::{Value, json};

use super::branches::tracking_count;

/// Git arguments for the branch summary shared by local and node status.
pub const BRANCH_STATUS_ARGS: &[&str] = &[
    "for-each-ref",
    "--format=%(HEAD)\t%(refname:short)\t%(upstream:short)\t%(upstream:track)",
    "refs/heads/",
];

/// Maximum time budget for retrieving branch status.
pub const BRANCH_STATUS_TIMEOUT: Duration = Duration::from_secs(10);

/// Return local Git metadata and counts supplied by trusted project state.
pub async fn get_local_status(
    checkout: Option<&Path>,
    worktree_count: usize,
    clone_count: usize,
) -> (StatusCode, Value) {
    status_with_git(checkout, worktree_count, clone_count, run_git_in_c_locale).await
}

async fn status_with_git(
    checkout: Option<&Path>,
    worktree_count: usize,
    clone_count: usize,
    git: impl FnOnce(&Path, &[OsString], Duration) -> Result<GitOutput, GitChildError> + Send + 'static,
) -> (StatusCode, Value) {
    let stdout = if let Some(checkout) = checkout.map(Path::to_path_buf) {
        let result = tokio::task::spawn_blocking(move || {
            let args: Vec<_> = BRANCH_STATUS_ARGS.iter().map(OsString::from).collect();
            git(&checkout, &args, BRANCH_STATUS_TIMEOUT)
        })
        .await;
        match result {
            Ok(Ok(output)) if output.status == GitExit::Code(0) => output.stdout,
            Ok(Ok(output))
                if output.status == GitExit::Code(128)
                    && output
                        .stderr
                        .starts_with(b"fatal: not a git repository (or any ") =>
            {
                Vec::new()
            }
            Ok(Err(GitChildError::TimedOut)) => {
                return (
                    StatusCode::GATEWAY_TIMEOUT,
                    json!({"detail": "Git status timed out"}),
                );
            }
            _ => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"detail": "Git status unavailable"}),
                );
            }
        }
    } else {
        Vec::new()
    };
    let stdout = String::from_utf8_lossy(&stdout);
    let status = parse_branch_status(&stdout);
    (
        StatusCode::OK,
        json!({
            "current_branch": status.current,
            "branch_count": status.branch_count,
            "worktree_count": worktree_count,
            "clone_count": clone_count,
            "repo_path": checkout.map(Path::to_string_lossy),
            "ahead": status.ahead,
            "behind": status.behind,
        }),
    )
}

/// The checkout fields returned by the branch summary.
#[derive(Default)]
pub struct BranchStatus<'a> {
    pub current: Option<&'a str>,
    pub branch_count: u64,
    pub ahead: Option<i64>,
    pub behind: Option<i64>,
}

/// Parse the branch status fields shared by local and node checkout reads.
pub fn parse_branch_status(stdout: &str) -> BranchStatus<'_> {
    let mut status = BranchStatus::default();
    // Match Python's splitlines, which treats Unicode line separators as boundaries too.
    let lines = stdout.split([
        '\n', '\r', '\u{000b}', '\u{000c}', '\u{001c}', '\u{001d}', '\u{001e}', '\u{0085}',
        '\u{2028}', '\u{2029}',
    ]);
    for line in lines.filter(|line| !line.is_empty()) {
        status.branch_count += 1;
        let mut columns = line.splitn(4, '\t');
        if columns.next().unwrap_or_default().trim() != "*" {
            continue;
        }
        status.current = Some(columns.next().unwrap_or_default());
        let upstream = columns.next().unwrap_or_default();
        if !upstream.is_empty() {
            let tracking = columns.next().unwrap_or_default();
            status.ahead = Some(tracking_count(tracking, "[ahead "));
            status.behind = Some(tracking_count(tracking, "behind "));
        }
    }
    status
}

#[cfg(test)]
mod tests;
