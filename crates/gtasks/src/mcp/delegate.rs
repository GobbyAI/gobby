//! `delegate_task` for the calling session (`tasks/_session.py:38-66`).
//!
//! The task resolves as Python's `resolve_task_id_for_mcp` resolves it and the receiving
//! session in the task's project, as `resolve_session_reference` does; storage then checks the
//! reason, self-delegation and, under the task's row lock, the caller's standing and both
//! sessions ([`claims::delegate_task`]). Every refusal is Python's `{"error": str(exc)}`.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use gobby_core::session_ref::{SessionRefError, resolve_reference};
use serde_json::{Value, json};
use uuid::Uuid;

use super::descriptors::{DELEGATE_TASK_BRIEF, DELEGATE_TASK_DESCRIPTION, DELEGATE_TASK_SCHEMA};
use super::update::caller;
use super::{Arguments, pool_failure, raised, recorded, scope, tool, write_failure};
use crate::model::isoformat;
use crate::write::WriteError;
use crate::write::claims::{self, TaskDelegation};

recorded!(DelegateTask, DELEGATE_TASK_SCHEMA);

pub(super) fn tools(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<DelegateTask, _, _>(
        pool,
        "delegate_task",
        DELEGATE_TASK_DESCRIPTION,
        DELEGATE_TASK_BRIEF,
        delegate_task,
    )]
}

async fn delegate_task(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<DelegateTask>,
) -> Result<Value, ToolError> {
    let Some(caller) = caller(&pool, &context, "delegate_task").await? else {
        return Ok(failure(
            "No session context available. Ensure session_id is set.",
        ));
    };
    let reference = arguments
        .str("task_id")
        .ok_or_else(|| raised("task_id is required"))?;
    let target_ref = arguments
        .str("delegated_to_session_ref")
        .ok_or_else(|| raised("delegated_to_session_ref is required"))?;
    let reason = arguments
        .str("reason")
        .ok_or_else(|| raised("reason is required"))?;
    let (task, target) = {
        let client = pool.get().await.map_err(pool_failure)?;
        let task = match scope::task_id(&client, &context, reference, None).await? {
            Ok(id) => Uuid::parse_str(&id).map_err(raised)?,
            Err(error) => return Ok(failure(error)),
        };
        let Some(row) = client
            .query_opt("SELECT project_id::text FROM tasks WHERE id = $1", &[&task])
            .await
            .map_err(raised)?
        else {
            return Ok(failure(format!("Task {reference} not found")));
        };
        let project: Option<String> = row.get(0);
        let target = match resolve_reference(&client, target_ref, project.as_deref()).await {
            Ok(id) => Uuid::parse_str(&id).map_err(raised)?,
            Err(SessionRefError::Query(error)) => return Err(raised(error)),
            Err(refusal) => return Ok(failure(refusal)),
        };
        (task, target)
    };
    let delegation = TaskDelegation {
        task_id: task,
        caller,
        target,
        reason,
    };
    match claims::delegate_task(&pool, &delegation).await {
        Ok(delegated) => Ok(json!({
            "task_id": delegated.task_id.to_string(),
            "delegated_to_session_ref": target_ref,
            "delegated_to_session_id": delegated.delegated_to.to_string(),
            "delegated_by_session_id": delegated.delegated_by.to_string(),
            "reason": delegated.reason,
            "delegated_at": isoformat(delegated.delegated_at),
        })),
        Err(WriteError::Invalid(message)) => Ok(failure(message)),
        Err(error) => Err(write_failure(error)),
    }
}

/// Python's `{"error": str(exc)}`; the dispatcher appends `"success": false` after it.
fn failure(error: impl std::fmt::Display) -> Value {
    json!({"error": error.to_string()})
}
