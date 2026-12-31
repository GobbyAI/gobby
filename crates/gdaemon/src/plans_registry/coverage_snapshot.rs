//! Read the task tree and optional evidence metadata from the same hub snapshot.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition};
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_plans::coverage::coverage_tasks;
use gobby_tasks::diff::task_commits;
use gobby_tasks::refs::resolve_mcp_task_reference_in;
use gobby_tasks::session_refs::latest_landed_tip_in;
use serde_json::{Value, json};
use uuid::Uuid;

use super::service::{Refusal, require_owner, resolve_project};

pub(super) fn definition(pool: &Arc<Pool>) -> ToolDefinition {
    let pool = Arc::clone(pool);
    ToolDefinition::from_input_schema(
        "get_coverage_snapshot",
        "Read the complete task snapshot for plan coverage and optional task evidence metadata.",
        json!({
            "type": "object",
            "properties": {
                "project_id": {"type": "string", "minLength": 1},
                "evidence": {
                    "type": "object",
                    "properties": {
                        "kind": {"enum": ["task-diff", "worktree-diff"]},
                        "task_ref": {"type": "string", "minLength": 1}
                    },
                    "required": ["kind", "task_ref"],
                    "additionalProperties": false
                }
            },
            "required": ["project_id"],
            "additionalProperties": false
        }),
        move |context, args| {
            let pool = Arc::clone(&pool);
            async move {
                let result = pool
                    .read_snapshot(async |tx| read(tx, &context, &args).await)
                    .await;
                Ok(result.unwrap_or_else(|refusal| {
                    let code = match refusal {
                        Refusal::InvalidProject(_) => "invalid_project",
                        Refusal::MachineOwnerRequired => "forbidden",
                        _ => "coverage_snapshot_refused",
                    };
                    json!({"ok": false, "error": code, "message": refusal.message()})
                }))
            }
        },
    )
    .read_only(true)
}

async fn read(tx: &Transaction<'_>, context: &ToolContext, args: &Value) -> Result<Value, Refusal> {
    require_owner(tx, context).await?;
    let project = resolve_project(tx, args["project_id"].as_str(), context)
        .await?
        .ok_or(Refusal::ProjectRequired)?;
    let evidence = match args.get("evidence") {
        Some(request) => evidence_metadata(tx, context, project, request).await?,
        None => Value::Null,
    };
    Ok(json!({"tasks": coverage_tasks(tx, project).await?, "evidence": evidence}))
}

async fn evidence_metadata(
    tx: &Transaction<'_>,
    context: &ToolContext,
    project: Uuid,
    request: &Value,
) -> Result<Value, Refusal> {
    let reference = request["task_ref"].as_str().unwrap_or_default();
    let id = match resolve_mcp_task_reference_in(tx, reference, &project.to_string()).await? {
        Ok(id) => id,
        Err(error) => return Ok(json!({"error": error})),
    };
    if request["kind"] == "task-diff" {
        let row = tx
            .query_opt(
                "SELECT commits, closed_commit_sha FROM tasks
                  WHERE id = $1::text::uuid AND project_id = $2",
                &[&id, &project],
            )
            .await?;
        let Some(row) = row else {
            return Ok(json!({"error": format!("Task not found: {reference}")}));
        };
        let commits: Option<Value> = row.try_get(0)?;
        let closed: Option<String> = row.try_get(1)?;
        return Ok(
            json!({"commits": task_commits(&commits.unwrap_or(Value::Null), closed.as_deref())}),
        );
    }
    worktree_metadata(tx, context, project, &id, reference).await
}

async fn worktree_metadata(
    tx: &Transaction<'_>,
    context: &ToolContext,
    project: Uuid,
    id: &str,
    reference: &str,
) -> Result<Value, Refusal> {
    let machine = context
        .machine_id
        .as_deref()
        .ok_or(Refusal::MachineRequired)?;
    let row = tx
        .query_opt(
            "SELECT a.task_id, COALESCE(w.worktree_path, c.clone_path),
                    CASE WHEN w.id IS NOT NULL OR c.id IS NOT NULL THEN a.base_commit_sha END,
                    COALESCE(w.base_branch, c.base_branch)
             FROM tasks t
             LEFT JOIN task_artifacts a ON a.task_id = t.id
             LEFT JOIN worktrees w ON w.id = a.worktree_id AND w.machine_id::text = $3
                 AND w.worktree_path = a.worktree_path
             LEFT JOIN clones c ON c.id = a.clone_id AND c.machine_id::text = $3
                 AND c.clone_path = a.clone_path
             WHERE t.id = $1::text::uuid AND t.project_id = $2",
            &[&id, &project, &machine],
        )
        .await?;
    let Some(row) = row else {
        return Ok(json!({"error": format!("Task not found: {reference}")}));
    };
    if row.try_get::<_, Option<Uuid>>(0)?.is_none() {
        return Ok(json!({"artifacts": null}));
    }
    let path: Option<String> = row.try_get(1)?;
    let base_commit: Option<String> = row.try_get(2)?;
    let base_branch: Option<String> = row.try_get(3)?;
    let landed_tip = match base_branch.as_deref().filter(|branch| !branch.is_empty()) {
        Some(branch) => latest_landed_tip_in(tx, project, branch).await?,
        None => None,
    };
    Ok(
        json!({"artifacts": {"path": path, "base_commit_sha": base_commit, "landed_tip": landed_tip}}),
    )
}
