//! Read-side checks for checkpointing an ended child agent's task worktree.

use std::{path::PathBuf, time::SystemTime};

use gobby_core::{
    postgres_pool::{Pool, Transaction, TransactionError},
    session_ref::python_uuid,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// Recorded facts for the task-owned branch, to recheck under the write authority.
pub struct CheckpointBoundary {
    pub run_id: Uuid,
    pub machine_id: Uuid,
    pub task_id: Uuid,
    pub project_id: Uuid,
    pub task_seq: i64,
    pub task_owner: Option<Uuid>,
    pub child: Uuid,
    pub coordinator: Uuid,
    pub worktree_id: Uuid,
    pub worktree_path: PathBuf,
    pub branch: Option<String>,
    pub started_at: Option<SystemTime>,
    pub completed_at: Option<SystemTime>,
}

/// Inspect the persisted boundary without opening the checkout or claiming it.
pub async fn inspect(
    pool: &Pool,
    caller: Uuid,
    run_ref: &str,
) -> Result<Result<CheckpointBoundary, Value>, TransactionError> {
    let Some(run_id) = python_uuid(run_ref).and_then(|id| Uuid::parse_str(&id).ok()) else {
        return Ok(Err(error(
            "run_not_found",
            format!("Agent run {run_ref} not found"),
        )));
    };
    pool.read_snapshot(async |tx| lookup(tx, caller, run_id, run_ref).await)
        .await
}

async fn lookup(
    tx: &Transaction<'_>,
    caller: Uuid,
    run_id: Uuid,
    run_ref: &str,
) -> Result<Result<CheckpointBoundary, Value>, TransactionError> {
    let Some(run) = tx
        .query_opt(
            "SELECT status, parent_session_id, child_session_id, task_id,
                worktree_id, machine_id, started_at, completed_at
         FROM agent_runs WHERE id = $1",
            &[&run_id],
        )
        .await?
    else {
        return Ok(Err(error(
            "run_not_found",
            format!("Agent run {run_ref} not found"),
        )));
    };
    let status: &str = run.get(0);
    if matches!(status, "queued" | "pending" | "running") {
        return Ok(Err(error(
            "run_active",
            format!("Agent run {run_ref} is still {status}; terminate it before checkpointing"),
        )));
    }
    if run.get::<_, Uuid>(1) != caller {
        return Ok(Err(error(
            "coordinator_required",
            "Only the terminal run's parent coordinator may checkpoint its worktree",
        )));
    }
    if !matches!(
        status,
        "success" | "error" | "timeout" | "cancelled" | "completed"
    ) {
        return Ok(Err(error(
            "invalid_agent_boundary",
            "Agent run has no recognized terminal status",
        )));
    }
    let (Some(child), Some(task_id)) =
        (run.get::<_, Option<Uuid>>(2), run.get::<_, Option<Uuid>>(3))
    else {
        return Ok(Err(error(
            "invalid_agent_boundary",
            "Agent run has no task or child session boundary",
        )));
    };
    let Some(worktree_id) = run.get::<_, Option<Uuid>>(4) else {
        return Ok(Err(error(
            "isolated_worktree_required",
            "Agent run did not use an isolated worktree",
        )));
    };
    let Some(task) = tx
        .query_opt(
            "SELECT seq_num::bigint, project_id, closed_at IS NOT NULL, claimed_by_session_id
         FROM tasks WHERE id = $1",
            &[&task_id],
        )
        .await?
    else {
        return Ok(Err(error(
            "task_not_found",
            format!("Task {task_id} not found"),
        )));
    };
    let Some(task_seq) = task.get::<_, Option<i64>>(0) else {
        return Ok(Err(error(
            "task_not_found",
            "Task has no project sequence number",
        )));
    };
    if task.get::<_, bool>(2) {
        return Ok(Err(error(
            "task_closed",
            "Closed tasks cannot receive recovery checkpoints",
        )));
    }
    let task_owner: Option<Uuid> = task.get(3);
    if task_owner.is_some_and(|owner| owner != caller && owner != child) {
        return Ok(Err(error(
            "foreign_task_owner",
            "The task is owned by a session outside this coordinator recovery boundary",
        )));
    }
    if let Some(active) = tx
        .query_opt(
            "SELECT id FROM agent_runs WHERE task_id = $1 AND status IN ('pending', 'running')
         ORDER BY created_at DESC LIMIT 1",
            &[&task_id],
        )
        .await?
    {
        let active: Uuid = active.get(0);
        return Ok(Err(error(
            "run_active",
            format!("Task already has active agent run {active}"),
        )));
    }
    if let Some(active) = tx
        .query_opt(
            "SELECT id FROM agent_runs WHERE worktree_id = $1 AND status IN ('pending', 'running')
         ORDER BY created_at DESC LIMIT 1",
            &[&worktree_id],
        )
        .await?
    {
        let active: Uuid = active.get(0);
        return Ok(Err(error(
            "run_active",
            format!("Worktree already has active agent run {active}"),
        )));
    }
    let Some(worktree) = tx.query_opt(
        "SELECT task_id, project_id, workspace_role, status, machine_id, worktree_path, branch_name
         FROM worktrees WHERE id = $1",
        &[&worktree_id],
    ).await? else {
        return Ok(Err(error("worktree_not_found", format!("Worktree {worktree_id} not found"))));
    };
    let project_id: Uuid = task.get(1);
    if worktree.get::<_, Option<Uuid>>(0) != Some(task_id)
        || worktree.get::<_, Uuid>(1) != project_id
        || worktree.get::<_, &str>(2) != "task"
        || worktree.get::<_, &str>(3) != "active"
    {
        return Ok(Err(error(
            "isolated_worktree_required",
            "Agent run is not bound to an active task-isolation worktree",
        )));
    }
    let machine_id: Uuid = run.get(5);
    if worktree.get::<_, Uuid>(4) != machine_id {
        return Ok(Err(error(
            "foreign_worktree",
            "Agent run and worktree belong to different machines",
        )));
    }
    Ok(Ok(CheckpointBoundary {
        run_id,
        machine_id,
        task_id,
        project_id,
        task_seq,
        task_owner,
        child,
        coordinator: caller,
        worktree_id,
        worktree_path: PathBuf::from(worktree.get::<_, &str>(5)),
        branch: worktree.get(6),
        started_at: run.get(6),
        completed_at: run.get(7),
    }))
}

fn error(code: &str, error: impl Into<Value>) -> Value {
    json!({"success": false, "error": error.into(), "error_code": code})
}
