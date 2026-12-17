//! Dormant branch listing for a checkout selected by admission.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use gobby_core::git_child::{GitChildError, GitExit, GitOutput, run_git_in_c_locale};
use serde_json::{Value, json};
use uuid::Uuid;

const CURRENT: &[&str] = &["branch", "--show-current"];
const LOCAL: &[&str] = &[
    "for-each-ref",
    "--format=%(refname:short)\t%(upstream:short)\t%(upstream:track)\t%(committerdate:iso8601)",
    "refs/heads/",
];
const REMOTE: &[&str] = &[
    "for-each-ref",
    "--format=%(refname:short)\t%(committerdate:iso8601)",
    "refs/remotes/origin/",
];

/// List branches in the admitted checkout. Worktree IDs must come from that project's local records.
/// Pass an empty map when no project was explicitly selected or worktree storage is unavailable.
pub async fn list_branches(
    checkout: Option<&Path>,
    worktree_ids: &HashMap<String, Uuid>,
) -> (StatusCode, Value) {
    list_with_git(checkout, worktree_ids, run_git_in_c_locale).await
}

async fn list_with_git(
    checkout: Option<&Path>,
    worktree_ids: &HashMap<String, Uuid>,
    git: impl FnMut(&Path, &[OsString], Duration) -> Result<GitOutput, GitChildError> + Send + 'static,
) -> (StatusCode, Value) {
    let Some(checkout) = checkout.map(Path::to_path_buf) else {
        return (
            StatusCode::OK,
            json!({"branches": [], "current_branch": null}),
        );
    };
    // Git discovers the repository from the admitted location, including a plain subfolder.
    let snapshot = tokio::task::spawn_blocking(move || read_checkout(&checkout, git))
        .await
        .unwrap_or_default();
    let branches = branch_rows(&snapshot, worktree_ids);
    (
        StatusCode::OK,
        json!({"branches": branches, "current_branch": snapshot.current}),
    )
}

#[derive(Default)]
struct BranchSnapshot {
    current: Option<String>,
    local: Vec<u8>,
    remote: Vec<u8>,
}

fn read_checkout(
    checkout: &Path,
    mut git: impl FnMut(&Path, &[OsString], Duration) -> Result<GitOutput, GitChildError>,
) -> BranchSnapshot {
    let mut read = |args: &[&str], seconds| {
        let args: Vec<_> = args.iter().map(OsString::from).collect();
        git(checkout, &args, Duration::from_secs(seconds))
            .map(|output| (output.status == GitExit::Code(0)).then_some(output.stdout))
    };
    let mut snapshot = BranchSnapshot::default();
    let Ok(current) = read(CURRENT, 10) else {
        return snapshot;
    };
    snapshot.current = current.map(|stdout| String::from_utf8_lossy(&stdout).trim().to_owned());
    let Ok(local) = read(LOCAL, 15) else {
        return snapshot;
    };
    snapshot.local = local.unwrap_or_default();
    snapshot.remote = read(REMOTE, 15).ok().flatten().unwrap_or_default();
    snapshot
}

fn branch_rows(snapshot: &BranchSnapshot, worktree_ids: &HashMap<String, Uuid>) -> Vec<Value> {
    let mut rows = Vec::new();
    let local = String::from_utf8_lossy(&snapshot.local);
    let mut local_names = HashSet::new();
    for line in local
        .trim()
        .split('\n')
        .filter(|line| !line.trim().is_empty())
    {
        let mut columns = line.split('\t');
        let name = columns.next().unwrap_or_default();
        let tracking = columns.nth(1).unwrap_or_default();
        let date = columns.next().unwrap_or_default();
        let ahead = tracking_count(tracking, "[ahead ");
        let behind = tracking_count(tracking, "behind ");
        local_names.insert(name);
        rows.push(json!({
            "name": name, "is_current": snapshot.current.as_deref() == Some(name), "is_remote": false,
            "ahead": ahead, "behind": behind, "last_commit_date": date,
            "worktree_id": worktree_ids.get(name).map(Uuid::to_string),
        }));
    }

    let remote = String::from_utf8_lossy(&snapshot.remote);
    for line in remote
        .trim()
        .split('\n')
        .filter(|line| !line.trim().is_empty())
    {
        let mut columns = line.split('\t');
        let name = columns.next().unwrap_or_default();
        let name = name.strip_prefix("origin/").unwrap_or(name);
        if name == "HEAD" || local_names.contains(name) {
            continue;
        }
        rows.push(json!({
            "name": name, "is_current": false, "is_remote": true, "ahead": 0, "behind": 0,
            "last_commit_date": columns.next().unwrap_or_default(), "worktree_id": null,
        }));
    }
    rows
}

pub(super) fn tracking_count(value: &str, prefix: &str) -> i64 {
    value
        .split_once(prefix)
        .and_then(|(_, count)| count.split([',', ']']).next())
        .and_then(|count| count.trim().parse().ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
