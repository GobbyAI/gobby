//! Derive observed task file annotations from linked Git commits.

use std::collections::BTreeSet;
use std::time::Duration;

use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};
use gobby_core::postgres_pool::{Pool, TransactionError};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{WriteError, column};
use crate::git::{ProjectCheckoutScope, resolve_project_repo_path};

const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Refresh the observed annotations for a task in the admitted checkout's project.
/// Git runs outside the write transaction. The write only uses a current commit list.
pub async fn update_observed_files(
    pool: &Pool,
    git: &DaemonGit,
    checkout: &ProjectCheckoutScope<'_>,
    task_id: &str,
    require_commits: bool,
) -> Result<Value, WriteError> {
    let project_id = checkout.project_id;
    let (repo, snapshot, commits) = {
        let client = pool.get().await.map_err(TransactionError::Pool)?;
        let row = client
            .query_opt(
                "SELECT commits FROM tasks WHERE id = $1::text::uuid AND project_id = $2::text::uuid",
                &[&task_id, &project_id],
            )
            .await
            .map_err(TransactionError::Server)?
            .ok_or_else(|| WriteError::NotFound(task_id.to_owned()))?;
        let snapshot: Option<Value> = column(&row, 0)?;
        let commits = match snapshot.as_ref().filter(|value| !value.is_null()) {
            Some(value) => Vec::<String>::deserialize(value)
                .map_err(|_| WriteError::Invalid("Invalid linked commit list".to_owned()))?,
            None => Vec::new(),
        };
        if commits.is_empty() {
            return Ok(if require_commits {
                json!({"error": "No linked commits found for task. Commits are required for this action."})
            } else {
                result(task_id, 0, &[])
            });
        }
        let Ok(repo) = resolve_project_repo_path(&client, checkout)
            .await
            .map_err(TransactionError::Server)?
        else {
            let mut unavailable = result(task_id, 0, &[]);
            unavailable["error"] = json!("No repository path available for task project");
            return Ok(unavailable);
        };
        (repo, snapshot, commits)
    };

    let mut files = BTreeSet::new();
    for commit in &commits {
        if !(4..=64).contains(&commit.len()) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(WriteError::Invalid("Invalid linked commit ID".to_owned()));
        }
        let args = [
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "-r",
            commit,
            "--",
        ];
        let outcome = git.run(GitRequest::new(&repo, args, GIT_TIMEOUT)).await;
        match outcome {
            GitOutcome::Exited {
                code: 0, stdout, ..
            } => {
                let paths = String::from_utf8(stdout)
                    .map_err(|_| WriteError::Invalid("Git file list is not UTF-8".to_owned()))?;
                files.extend(paths.trim().lines().map(str::to_owned));
            }
            _ => {
                let mut unavailable = result(task_id, 0, &[]);
                unavailable["error"] = json!(format!(
                    "Git is unavailable while inspecting commit {commit}"
                ));
                return Ok(unavailable);
            }
        }
    }
    let files: Vec<_> = files.into_iter().collect();
    if !files.is_empty() {
        pool.transaction(None, async |tx| {
            // Serialize annotation replacements and reject a snapshot made stale by link/unlink.
            tx.query_opt(
                "SELECT 1 FROM tasks WHERE id = $1::text::uuid AND project_id = $2::text::uuid
                   AND commits IS NOT DISTINCT FROM $3::jsonb FOR UPDATE",
                &[&task_id, &project_id, &snapshot],
            )
            .await?
            .ok_or_else(|| {
                WriteError::Invalid("Task or linked commits changed while inspecting Git".to_owned())
            })?;
            tx.execute(
                "DELETE FROM task_affected_files WHERE task_id = $1::text::uuid
                   AND annotation_source = 'observed'",
                &[&task_id],
            )
            .await?;
            tx.execute(
                "INSERT INTO task_affected_files (task_id, file_path, annotation_source)
                 SELECT $1::text::uuid, file_path, 'observed' FROM unnest($2::text[]) AS paths(file_path)
                 ON CONFLICT (task_id, file_path) DO NOTHING",
                &[&task_id, &files],
            )
            .await?;
            Ok::<(), WriteError>(())
        })
        .await?;
    }
    Ok(result(task_id, commits.len(), &files))
}

fn result(task_id: &str, commits_processed: usize, files: &[String]) -> Value {
    json!({
        "task_id": task_id,
        "commits_processed": commits_processed,
        "files_observed": files.len(),
        "files": files
    })
}
