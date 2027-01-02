//! Worktree detail reads with Git enrichment when supported.

use gobby_core::domain_error::DomainError;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Reader, failure, pluck};
use crate::checkout_git::LocalGit;

/// The fields Python's `Worktree.to_dict` answers, in its order.
pub(crate) const ROW: &[&str] = &[
    "id",
    "project_id",
    "machine_id",
    "task_id",
    "branch_name",
    "worktree_path",
    "base_branch",
    "agent_session_id",
    "status",
    "created_at",
    "updated_at",
    "last_activity_at",
    "merged_at",
    "merge_state",
    "cleanup_after",
    "workspace_role",
];

/// Python resolves and reads the worktree id across projects; only the caller's own
/// authorization (machine owner, browser project scope) narrows it.
pub(super) async fn get(reader: &Reader<'_>, arguments: &Value) -> Result<Value, DomainError> {
    let Some(reference) = arguments["worktree_id"].as_str() else {
        return Ok(failure("Missing or invalid worktree_id"));
    };
    let id = match resolve(reader, reference).await? {
        Ok(id) => id,
        Err(message) => return Ok(failure(message)),
    };
    let conn = reader.pool.get().await.map_err(DomainError::internal)?;
    let row: Option<Value> = conn
        .query_opt(
            "SELECT to_jsonb(w) FROM worktrees w JOIN machines m ON m.id=w.machine_id WHERE w.id=$1 AND ($2::uuid IS NULL OR m.owner_user_id=$2) AND ($3::uuid IS NULL OR w.project_id=$3)",
            &[&id, &reader.owner, &reader.confined_project],
        )
        .await
        .map_err(DomainError::internal)?
        .map(|row| row.get(0));
    drop(conn);
    let Some(row) = row else {
        return Ok(failure(format!("Worktree '{id}' not found")));
    };
    // Another machine's checkout answers from its row alone, as the hub's remote get does.
    if row["machine_id"]
        .as_str()
        .and_then(|id| id.parse::<Uuid>().ok())
        != Some(reader.local)
    {
        return Ok(json!({"worktree":pluck(&row, ROW),"git_status":null}));
    }
    let local = LocalGit::open(&reader.pool, reader.local, &row).await?;
    let git_status = local.status(&row).await;
    Ok(json!({"worktree":local.merge_state(&row).await,"git_status":git_status}))
}

/// Python reads the task's worktree across projects; `project` only resolves a `#N`.
pub(super) async fn by_task(
    reader: &Reader<'_>,
    project: Option<Uuid>,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let Some(reference) = arguments["task_id"].as_str() else {
        return Ok(failure("Missing or invalid task_id"));
    };
    reader.machine(None).await?;
    let task = match reader.task(project, reference).await? {
        Ok(id) => id,
        Err(error) => return Ok(failure(error)),
    };
    let conn = reader.pool.get().await.map_err(DomainError::internal)?;
    let row: Option<Value> = conn
        .query_opt(
            "SELECT to_jsonb(w) FROM worktrees w WHERE ($1::uuid IS NULL OR w.project_id=$1) AND w.machine_id=$2 AND w.task_id=$3 AND w.status IS DISTINCT FROM 'deleting' AND ($4::uuid IS NULL OR EXISTS (SELECT 1 FROM machines m WHERE m.id=$2 AND m.owner_user_id=$4)) ORDER BY CASE w.status WHEN 'active' THEN 0 WHEN 'stale' THEN 1 WHEN 'merged' THEN 2 WHEN 'abandoned' THEN 3 ELSE 4 END, w.updated_at DESC, w.created_at DESC LIMIT 1",
            &[&reader.confined_project, &reader.local, &task, &reader.owner],
        )
        .await
        .map_err(DomainError::internal)?
        .map(|row| row.get(0));
    drop(conn);
    let Some(row) = row else {
        return Ok(json!({"worktree":null}));
    };
    let local = LocalGit::open(&reader.pool, reader.local, &row).await?;
    Ok(json!({"worktree":local.merge_state(&row).await}))
}

/// A full UUID, else a unique id prefix among all worktrees the caller may read, as Python's
/// `resolve_reference` takes it. The inner error is the caller-facing refusal.
pub(super) async fn resolve(
    reader: &Reader<'_>,
    reference: &str,
) -> Result<Result<Uuid, String>, DomainError> {
    let reference = reference.trim();
    if let Ok(id) = Uuid::parse_str(reference) {
        return Ok(Ok(id));
    }
    let not_found = || Err(format!("Worktree '{reference}' not found"));
    if reference.is_empty()
        || !reference
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return Ok(not_found());
    }
    let conn = reader.pool.get().await.map_err(DomainError::internal)?;
    let rows = conn
        .query(
            "SELECT w.id FROM worktrees w JOIN machines m ON m.id=w.machine_id WHERE starts_with(w.id::text, $1) AND ($2::uuid IS NULL OR m.owner_user_id=$2) AND ($3::uuid IS NULL OR w.project_id=$3) ORDER BY w.id LIMIT 2",
            &[&reference, &reader.owner, &reader.confined_project],
        )
        .await
        .map_err(DomainError::internal)?;
    let ids: Vec<Uuid> = rows.iter().map(|row| row.get(0)).collect();
    Ok(match ids.as_slice() {
        [id] => Ok(*id),
        [] => not_found(),
        [first, second, ..] => Err(format!(
            "Ambiguous worktree reference '{reference}' matches: {first}, {second}. Pass the full worktree UUID to disambiguate."
        )),
    })
}

/// A branch name fully qualified, so short-ref ambiguity cannot leak in.
pub(crate) fn qualified(branch: &str) -> String {
    if branch.starts_with("refs/") {
        branch.to_owned()
    } else if branch.starts_with("origin/") {
        format!("refs/remotes/{branch}")
    } else {
        format!("refs/heads/{branch}")
    }
}
