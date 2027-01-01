//! Auto-link, link and unlink storage on an already-admitted checkout and task.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};
use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::session_ref::py_int;
use serde_json::Value;

use super::authority::task_commit::{
    AuthorizedTaskCommit, CommitAction, TaskCommitRequest, UNLINK_SESSION, admit_link_commit,
    admit_unlink_commit, authorize_operator_auto, authorize_operator_commit, authorize_task_commit,
    authorize_task_commit_as,
};
use super::authority::{
    AuthorizedAutoLink, ClaimActor, ClaimManager, SESSION_REQUIRED, auto_link_commit_available,
    require_claim_authority,
};
use super::history::{link_by_history, same_commit, task_refs};
use super::{AutoLinkResult, CommitError, LinkCommitRequest, UnlinkCommitRequest};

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
            return Err(CommitError::History(format!(
                "git log unavailable: {}",
                String::from_utf8_lossy(&stderr).trim()
            )));
        }
        GitOutcome::SpawnFailed(error) => {
            return Err(CommitError::History(format!(
                "git log unavailable: {error}"
            )));
        }
        GitOutcome::TimedOut { .. } => {
            return Err(CommitError::History(
                "git log unavailable: timed out".into(),
            ));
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
        admitted.claim_actor.lock_transition(tx).await?;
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

async fn locked_commit_links(
    tx: &Transaction<'_>,
    task_id: &str,
) -> Result<Vec<String>, CommitError> {
    let row = tx
        .query_one(
            "SELECT COALESCE(commits, '[]'::jsonb) FROM tasks WHERE id = $1::text::uuid FOR UPDATE",
            &[&task_id],
        )
        .await?;
    let value: Value = row.try_get(0)?;
    serde_json::from_value(value)
        .map_err(|error| CommitError::Git(format!("Invalid stored task commits: {error}")))
}

async fn write_commit_links(
    tx: &Transaction<'_>,
    task_id: &str,
    links: &[String],
) -> Result<(), CommitError> {
    let value = (!links.is_empty()).then(|| serde_json::json!(links));
    tx.execute(
        "UPDATE tasks SET commits = $2, updated_at = now() WHERE id = $1::text::uuid",
        &[&task_id, &value],
    )
    .await?;
    Ok(())
}

/// What `git merge-base --is-ancestor` established about two commits.
#[derive(Debug, PartialEq, Eq)]
enum Ancestry {
    Ancestor,
    NotAncestor,
    /// Git exited with an error, such as a commit it cannot resolve; the cause names it.
    Unresolved(String),
    /// Git gave no answer: it timed out, could not start or was killed; the cause names why.
    Unverified(String),
}

fn ancestry(outcome: GitOutcome) -> Ancestry {
    match outcome {
        GitOutcome::Exited { code: 0, .. } => Ancestry::Ancestor,
        GitOutcome::Exited { code: 1, .. } => Ancestry::NotAncestor,
        GitOutcome::Exited { code, stderr, .. } if code >= 2 => {
            let stderr = String::from_utf8_lossy(&stderr);
            Ancestry::Unresolved(match stderr.trim() {
                "" => format!("git merge-base exit {code}"),
                detail => format!("git merge-base exit {code}: {detail}"),
            })
        }
        GitOutcome::Exited { code, .. } => {
            Ancestry::Unverified(format!("git merge-base killed by signal {}", -code))
        }
        GitOutcome::SpawnFailed(failure) => {
            Ancestry::Unverified(format!("git could not start: {failure}"))
        }
        GitOutcome::TimedOut { timeout, .. } => Ancestry::Unverified(format!(
            "git merge-base timed out after {}s",
            timeout.as_secs()
        )),
    }
}

async fn probe_ancestry(git: &DaemonGit, checkout: &Path, base: &str, tip: &str) -> Ancestry {
    let args = ["merge-base", "--is-ancestor", "--", base, tip];
    ancestry(git.run(GitRequest::new(checkout, args, GIT_TIMEOUT)).await)
}

/// The refusal for a probe git could not answer; nothing is stored.
fn unverified(base: &str, tip: &str, cause: &str) -> CommitError {
    CommitError::Git(format!(
        "Could not verify that {base} is an ancestor of {tip} ({cause}). Nothing was linked; \
         retry once git can answer."
    ))
}

async fn persist_admitted_link(
    tx: &Transaction<'_>,
    task_id: &str,
    sha: &str,
    declared_candidate: bool,
    checkout: &Path,
    git: &DaemonGit,
) -> Result<Value, CommitError> {
    let mut links = locked_commit_links(tx, task_id).await?;
    let linked = links.iter().any(|link| same_commit(link, sha));
    if declared_candidate {
        for other in links.iter().filter(|link| !same_commit(link, sha)) {
            match probe_ancestry(git, checkout, other, sha).await {
                Ancestry::Ancestor => {}
                Ancestry::NotAncestor => {
                    return Err(CommitError::Git(
                        "Declared candidate must descend from every other linked commit.".into(),
                    ));
                }
                Ancestry::Unresolved(cause) | Ancestry::Unverified(cause) => {
                    return Err(unverified(other, sha, &cause));
                }
            }
        }
        if !linked {
            links.push(sha.to_owned());
            write_commit_links(tx, task_id, &links).await?;
        } else if links.last().is_some_and(|tip| !same_commit(tip, sha)) {
            links.sort_by_key(|link| same_commit(link, sha));
            write_commit_links(tx, task_id, &links).await?;
        }
    } else {
        // A commit git cannot resolve stays "not an ancestor" here, as before; only a probe
        // git could not answer at all refuses.
        let keep_tip = match links.last() {
            Some(tip) if !same_commit(tip, sha) => {
                match probe_ancestry(git, checkout, sha, tip).await {
                    Ancestry::Ancestor => Some(tip.clone()),
                    Ancestry::NotAncestor | Ancestry::Unresolved(_) => None,
                    Ancestry::Unverified(cause) => return Err(unverified(sha, tip, &cause)),
                }
            }
            _ => None,
        };
        if !linked {
            links.push(sha.to_owned());
        }
        let mut changed = !linked;
        if let Some(tip) = keep_tip {
            let matches_tip = |link: &String| same_commit(link, &tip);
            if !links.is_sorted_by_key(matches_tip) {
                links.sort_by_key(matches_tip);
                changed = true;
            }
        }
        if changed {
            write_commit_links(tx, task_id, &links).await?;
        }
    }
    Ok(serde_json::json!({
        "task_id": task_id,
        "commits": links,
        "declared_candidate": declared_candidate.then_some(sha),
    }))
}

async fn persist_admitted_unlink(
    tx: &Transaction<'_>,
    task_id: &str,
    sha: &str,
    reason: &str,
    actor: &str,
) -> Result<Value, CommitError> {
    let mut links = locked_commit_links(tx, task_id).await?;
    let prior_len = links.len();
    links.retain(|linked| !same_commit(linked, sha));
    if links.len() == prior_len {
        return Err(CommitError::Git(format!(
            "Commit {sha} is not linked to task {task_id}"
        )));
    }

    write_commit_links(tx, task_id, &links).await?;
    let reason = format!("Unlinked {sha}: {reason}");
    tx.execute(
        "INSERT INTO task_lifecycle_events (task_id, from_state, to_state, reason, by_actor)
         VALUES ($1::text::uuid, 'commit:linked', 'commit:unlinked', $2, $3)",
        &[&task_id, &reason, &actor],
    )
    .await?;
    Ok(serde_json::json!({"task_id": task_id, "commits": links, "unlinked": sha}))
}

/// The `link_commit` tool, under the dispatcher's verified caller context.
pub async fn link_task_commit(
    pool: &Pool,
    ctx: &ToolContext,
    request: &LinkCommitRequest<'_>,
) -> Result<Value, CommitError> {
    let task = authorize(
        pool,
        ctx,
        &TaskCommitRequest {
            action: CommitAction::Link,
            task_ref: request.task_id,
            project_path: request.project_path,
            current_machine: request.machine_id,
        },
    )
    .await?;
    let git = DaemonGit::new();
    let (machine, sha) = (request.machine_id, request.commit_sha);
    link_authorized(pool, &task, machine, sha, request.candidate, &git).await
}

/// The `unlink_commit` tool, under the dispatcher's verified caller context.
pub async fn unlink_task_commit(
    pool: &Pool,
    ctx: &ToolContext,
    request: &UnlinkCommitRequest<'_>,
) -> Result<Value, CommitError> {
    unlink_task_commit_with(pool, ctx, request, &DaemonGit::new()).await
}

/// [`unlink_task_commit`] with `git`.
pub(super) async fn unlink_task_commit_with(
    pool: &Pool,
    ctx: &ToolContext,
    request: &UnlinkCommitRequest<'_>,
    git: &DaemonGit,
) -> Result<Value, CommitError> {
    let task = authorize(
        pool,
        ctx,
        &TaskCommitRequest {
            action: CommitAction::Unlink,
            task_ref: request.task_id,
            project_path: request.project_path,
            current_machine: request.machine_id,
        },
    )
    .await?;
    let (machine, sha) = (request.machine_id, request.commit_sha);
    unlink_authorized(pool, &task, machine, sha, request.reason, git).await
}

pub(crate) async fn operator_auto_link(
    pool: &Pool,
    project: &str,
    machine: &str,
    task: Option<&str>,
    since: Option<&str>,
    checkout: Option<&str>,
) -> Result<AutoLinkResult, CommitError> {
    let admitted = {
        let client = pool.get().await.map_err(TransactionError::from)?;
        authorize_operator_auto(&client, project, machine, task, checkout).await?
    };
    auto_link_authorized(pool, &admitted, since, &DaemonGit::new()).await
}

pub(crate) async fn operator_link(
    pool: &Pool,
    project: &str,
    machine: &str,
    reference: &str,
    sha: &str,
    checkout: Option<&str>,
) -> Result<Value, CommitError> {
    let task = operator_task(pool, project, machine, reference, checkout).await?;
    link_authorized(pool, &task, machine, sha, false, &DaemonGit::new()).await
}

pub(crate) async fn operator_unlink(
    pool: &Pool,
    project: &str,
    machine: &str,
    reference: &str,
    sha: &str,
    reason: &str,
    checkout: Option<&str>,
) -> Result<Value, CommitError> {
    let task = operator_task(pool, project, machine, reference, checkout).await?;
    unlink_authorized(pool, &task, machine, sha, reason, &DaemonGit::new()).await
}

async fn operator_task(
    pool: &Pool,
    project: &str,
    machine: &str,
    reference: &str,
    checkout: Option<&str>,
) -> Result<AuthorizedTaskCommit, CommitError> {
    let client = pool.get().await.map_err(TransactionError::from)?;
    authorize_operator_commit(&client, project, machine, reference, checkout).await
}

/// Admit the call on a pooled connection, returned before storage takes its own.
async fn authorize(
    pool: &Pool,
    ctx: &ToolContext,
    request: &TaskCommitRequest<'_>,
) -> Result<AuthorizedTaskCommit, CommitError> {
    let refusal = {
        let client = pool.get().await.map_err(TransactionError::from)?;
        match authorize_task_commit(&client, ctx, request).await {
            Ok(task) => return Ok(task),
            Err(refusal) => refusal,
        }
    };
    let (tool, machine) = (request.action.name(), request.current_machine);
    let manager = ClaimManager::admit(pool, ctx, tool, machine, refusal).await?;
    let client = pool.get().await.map_err(TransactionError::from)?;
    authorize_task_commit_as(&client, ctx, request, Some(manager)).await
}

/// Lock the task row, then recheck the caller's claim under that lock.
async fn recheck_under_lock(
    tx: &Transaction<'_>,
    task: &AuthorizedTaskCommit,
    action: CommitAction,
) -> Result<(), CommitError> {
    task.claim_actor.lock_transition(tx).await?;
    tx.query_opt(
        "SELECT 1 FROM tasks WHERE id::text = $1 FOR UPDATE",
        &[&task.task_id],
    )
    .await?;
    require_claim_authority(tx, &task.task_id, &task.claim_actor, action.name()).await
}

/// Link an admitted task's commit: recheck, admit and store in one transaction.
async fn link_authorized(
    pool: &Pool,
    task: &AuthorizedTaskCommit,
    current_machine: &str,
    commit_sha: &str,
    candidate: bool,
    git: &DaemonGit,
) -> Result<Value, CommitError> {
    pool.transaction(None, async |tx| {
        recheck_under_lock(tx, task, CommitAction::Link).await?;
        let admitted =
            admit_link_commit(tx, task, current_machine, commit_sha, candidate, git).await?;
        let (sha, declared) = (&admitted.sha, admitted.declared_candidate);
        persist_admitted_link(tx, &task.task_id, sha, declared, &task.checkout, git).await
    })
    .await
}

/// Unlink an admitted task's commit: recheck, admit, store and audit in one transaction.
async fn unlink_authorized(
    pool: &Pool,
    task: &AuthorizedTaskCommit,
    current_machine: &str,
    commit_sha: &str,
    reason: &str,
    git: &DaemonGit,
) -> Result<Value, CommitError> {
    // Only the operator route admits an unlink without a session.
    let actor = task
        .session
        .as_deref()
        .or_else(|| matches!(task.claim_actor, ClaimActor::Operator).then_some("operator"))
        .ok_or_else(|| CommitError::Refused {
            code: SESSION_REQUIRED,
            message: UNLINK_SESSION.into(),
            details: None,
        })?;
    pool.transaction(None, async |tx| {
        recheck_under_lock(tx, task, CommitAction::Unlink).await?;
        let admitted =
            admit_unlink_commit(tx, task, current_machine, commit_sha, reason, git).await?;
        persist_admitted_unlink(tx, &task.task_id, &admitted.sha, &admitted.reason, actor).await
    })
    .await
}

#[cfg(test)]
#[path = "service/tests.rs"]
mod tests;
