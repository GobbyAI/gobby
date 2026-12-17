//! Dormant diff read for a checkout selected by admission.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use gobby_core::git_child::{GitChildError, GitExit, GitOutput, run_git_in_c_locale};
use serde_json::{Value, json};

use super::commits::{ref_repr, valid_ref};

const MAX_PATCH_CHARS: usize = 100_000;

/// Return the three-dot diff for refs in the admitted checkout.
pub async fn get_diff(
    checkout: Option<&Path>,
    base: Option<&str>,
    head: Option<&str>,
) -> (StatusCode, Value) {
    diff_with_git(checkout, base, head, run_git_in_c_locale).await
}

async fn diff_with_git(
    checkout: Option<&Path>,
    base: Option<&str>,
    head: Option<&str>,
    git: impl FnMut(&Path, &[OsString], Duration) -> Result<GitOutput, GitChildError> + Send + 'static,
) -> (StatusCode, Value) {
    let base = base.unwrap_or("main");
    let head = head.unwrap_or("HEAD");
    for (field, reference) in [("base", base), ("head", head)] {
        if !valid_ref(reference) {
            return (
                StatusCode::BAD_REQUEST,
                json!({"detail": format!("Invalid git ref for {field}: {}", ref_repr(reference))}),
            );
        }
    }
    let Some(checkout) = checkout.map(Path::to_path_buf) else {
        return (
            StatusCode::BAD_REQUEST,
            json!({"detail": "No repository path for project"}),
        );
    };

    let range = format!("{base}...{head}");
    let result = tokio::task::spawn_blocking(move || read_diff(&checkout, &range, git)).await;
    match result {
        Ok(Ok(body)) => (StatusCode::OK, body),
        Ok(Err(GitChildError::TimedOut)) => (
            StatusCode::GATEWAY_TIMEOUT,
            json!({"detail": "Diff computation timed out"}),
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"detail": "Failed to compute diff"}),
        ),
    }
}

fn read_diff(
    checkout: &Path,
    range: &str,
    mut git: impl FnMut(&Path, &[OsString], Duration) -> Result<GitOutput, GitChildError>,
) -> Result<Value, GitChildError> {
    let mut read = |option| -> Result<Vec<u8>, GitChildError> {
        // The admitted checkout is Git's starting point. The validated range is the only revision argument.
        let args: Vec<_> = ["diff", "--no-ext-diff", "--no-textconv"]
            .into_iter()
            .chain(option)
            .chain([range, "--"])
            .map(OsString::from)
            .collect();
        let output = git(checkout, &args, Duration::from_secs(30))?;
        Ok(if output.status == GitExit::Code(0) {
            output.stdout
        } else {
            Vec::new()
        })
    };
    let stat = read(Some("--stat"))?;
    let names = read(Some("--name-status"))?;
    let patch = read(None)?;

    let files: Vec<_> = String::from_utf8_lossy(&names)
        .trim()
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| line.split_once('\t'))
        .map(|(status, path)| json!({"status": status, "path": path}))
        .collect();
    let patch = String::from_utf8_lossy(&patch);
    let end = patch
        .char_indices()
        .nth(MAX_PATCH_CHARS)
        .map_or(patch.len(), |(index, _)| index);
    Ok(json!({"diff_stat": String::from_utf8_lossy(&stat), "files": files, "patch": &patch[..end]}))
}

#[cfg(test)]
mod tests;
