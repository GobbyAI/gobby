//! Auto-link service on an already-admitted checkout and project.

use std::collections::BTreeSet;
use std::time::Duration;

use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};
use gobby_core::postgres_pool::Pool;
use gobby_core::session_ref::py_int;
use serde_json::Value;

use super::authority::{AuthorizedAutoLink, auto_link_commit_available, require_claim_authority};
use super::history::{link_by_history, task_refs};
use super::{AutoLinkResult, CommitError};

const GIT_TIMEOUT: Duration = Duration::from_secs(30);

async fn isolation_branch(
    pool: &Pool,
    project: &str,
    task: &str,
) -> Result<Option<String>, CommitError> {
    pool.transaction(None, async |tx| {
        let mut current = Some(task.to_owned());
        let mut visited = BTreeSet::new();
        while let Some(id) = current {
            if !visited.insert(id.clone()) {
                break;
            }
            let row = tx.query_opt(
                "SELECT parent_task_id::text FROM tasks WHERE id::text = $1 AND project_id::text = $2",
                &[&id, &project],
            ).await?;
            let Some(row) = row else { break };
            let branch = tx.query_opt(
                "SELECT branch_name FROM (
                     SELECT branch_name, created_at, 0 AS kind FROM worktrees WHERE task_id::text = $1 AND project_id::text = $2
                     UNION ALL
                     SELECT branch_name, created_at, 1 AS kind FROM clones WHERE task_id::text = $1 AND project_id::text = $2
                 ) AS isolation WHERE branch_name IS NOT NULL AND branch_name <> ''
                 ORDER BY kind, created_at DESC LIMIT 1",
                &[&id, &project],
            ).await?;
            if let Some(branch) = branch {
                return Ok(Some(branch.try_get(0)?));
            }
            current = row.try_get(0)?;
        }
        Ok(None)
    }).await
}

async fn tagged_history(
    git: &DaemonGit,
    admitted: &AuthorizedAutoLink,
    branch: Option<&str>,
    since: Option<&str>,
) -> Result<Vec<(String, Vec<String>)>, CommitError> {
    let mut args = vec![
        "log".to_owned(),
        "--reverse".into(),
        "--pretty=format:%h|%s".into(),
    ];
    if let Some(since) = since.filter(|since| !since.is_empty()) {
        args.push(format!("--since={since}"));
    }
    let mut outcome = if let Some(branch) = branch {
        let mut revisions = args.clone();
        revisions.extend([format!("refs/heads/{branch}"), "HEAD".into(), "--".into()]);
        git.run(GitRequest::new(&admitted.cwd, revisions, GIT_TIMEOUT))
            .await
    } else {
        git.run(GitRequest::new(&admitted.cwd, args.clone(), GIT_TIMEOUT))
            .await
    };
    if branch.is_some() && !matches!(outcome, GitOutcome::Exited { code: 0, .. }) {
        outcome = git
            .run(GitRequest::new(&admitted.cwd, args, GIT_TIMEOUT))
            .await;
    }
    let stdout = match outcome {
        GitOutcome::Exited {
            code: 0, stdout, ..
        } => stdout,
        GitOutcome::Exited { stderr, .. } => {
            return Err(CommitError::Git(format!(
                "git log unavailable: {}",
                String::from_utf8_lossy(&stderr).trim()
            )));
        }
        GitOutcome::SpawnFailed(error) => {
            return Err(CommitError::Git(format!("git log unavailable: {error}")));
        }
        GitOutcome::TimedOut { .. } => {
            return Err(CommitError::Git("git log unavailable: timed out".into()));
        }
    };
    Ok(String::from_utf8_lossy(&stdout)
        .lines()
        .filter_map(|line| {
            let (sha, subject) = line.split_once('|')?;
            let refs = task_refs(subject, Some(&admitted.project_name));
            (!refs.is_empty()).then(|| (sha.to_owned(), refs))
        })
        .collect())
}

async fn resolve_ref(
    pool: &Pool,
    project: &str,
    reference: &str,
) -> Result<Option<String>, CommitError> {
    let Some(number) = reference
        .strip_prefix('#')
        .and_then(|n| py_int(n).ok())
        .and_then(|n| n.parse::<i32>().ok())
        .filter(|n| *n > 0)
    else {
        return Ok(None);
    };
    pool.transaction(None, async |tx| {
        let row = tx
            .query_opt(
                "SELECT id::text FROM tasks WHERE project_id::text = $1 AND seq_num = $2",
                &[&project, &number],
            )
            .await?;
        row.map(|row| row.try_get(0).map_err(CommitError::from))
            .transpose()
    })
    .await
}

async fn persist_link(
    pool: &Pool,
    admitted: &AuthorizedAutoLink,
    task: &str,
    sha: &str,
    history: &[String],
) -> Result<bool, CommitError> {
    pool.transaction(None, async |tx| {
        let row = tx.query_opt(
            "SELECT COALESCE(commits, '[]'::jsonb) FROM tasks WHERE id::text = $1 AND project_id::text = $2 FOR UPDATE",
            &[&task, &admitted.project_id],
        ).await?;
        let Some(row) = row else { return Ok(false) };
        let value: Value = row.try_get(0)?;
        let links: Vec<String> = serde_json::from_value(value).map_err(|error| CommitError::Git(format!("Invalid stored task commits: {error}")))?;
        if links.iter().any(|linked| linked == sha) {
            return Ok(false);
        }
        require_claim_authority(tx, task, &admitted.claim_actor, "auto_link_commits").await?;
        auto_link_commit_available(tx, task, sha, &admitted.cwd).await?;
        let next = link_by_history(&links, sha, history);
        if next != links {
            let next = serde_json::json!(next);
            tx.execute("UPDATE tasks SET commits = $2, updated_at = now() WHERE id::text = $1", &[&task, &next]).await?;
        }
        Ok(true)
    }).await
}

pub(super) async fn auto_link_authorized(
    pool: &Pool,
    admitted: &AuthorizedAutoLink,
    since: Option<&str>,
    git: &DaemonGit,
) -> Result<AutoLinkResult, CommitError> {
    let branch = match &admitted.task {
        Some(task) => isolation_branch(pool, &admitted.project_id, &task.id).await?,
        None => None,
    };
    let history = tagged_history(git, admitted, branch.as_deref(), since).await?;
    let shas: Vec<String> = history.iter().map(|(sha, _)| sha.clone()).collect();
    let mut result = AutoLinkResult::default();
    for (sha, refs) in &history {
        let mut task_matched = false;
        for reference in refs {
            if let Some(task) = &admitted.task {
                if task.accepted_refs.contains(reference) {
                    task_matched = true;
                    continue;
                }
                if resolve_ref(pool, &admitted.project_id, reference)
                    .await?
                    .is_some()
                {
                    continue;
                }
            } else if let Some(task) = resolve_ref(pool, &admitted.project_id, reference).await? {
                record_link(pool, admitted, &task, reference, sha, &shas, &mut result).await?;
                continue;
            }
            result.skipped += 1;
            result
                .skipped_refs
                .entry(reference.clone())
                .or_default()
                .push(sha.clone());
        }
        if task_matched && let Some(task) = &admitted.task {
            record_link(
                pool,
                admitted,
                &task.id,
                &task.display_ref,
                sha,
                &shas,
                &mut result,
            )
            .await?;
        }
    }
    Ok(result)
}

async fn record_link(
    pool: &Pool,
    admitted: &AuthorizedAutoLink,
    task: &str,
    reference: &str,
    sha: &str,
    history: &[String],
    result: &mut AutoLinkResult,
) -> Result<(), CommitError> {
    match persist_link(pool, admitted, task, sha, history).await {
        Ok(true) => {
            result.total_linked += 1;
            result
                .linked_tasks
                .entry(reference.to_owned())
                .or_default()
                .push(sha.to_owned());
        }
        Ok(false) | Err(CommitError::Refused { .. }) => result.skipped += 1,
        Err(error) => return Err(error),
    }
    Ok(())
}

#[cfg(test)]
#[path = "service/tests.rs"]
mod tests;

#[cfg(test)]
async fn persist_admitted_link(
    _tx: &gobby_core::postgres_pool::Transaction<'_>,
    _task_id: &str,
    _sha: &str,
    _declared_candidate: bool,
    _checkout: &std::path::Path,
    _git: &DaemonGit,
) -> Result<Value, CommitError> {
    Ok(Value::Null)
}

#[cfg(test)]
async fn persist_admitted_unlink(
    _tx: &gobby_core::postgres_pool::Transaction<'_>,
    _task_id: &str,
    _sha: &str,
    _reason: &str,
    _actor: &str,
) -> Result<Value, CommitError> {
    Ok(Value::Null)
}
