//! `delete_task` for the calling session (`tasks/_lifecycle_delete.py:19-66`).
//!
//! The delete, its claim authority and the cascade's reach are decided in one transaction
//! ([`crud::delete_claimed`]); the parent an open task leaves is evaluated after commit. A call
//! with no verified session may delete only tasks no session claims, as Python allows. Python's
//! MCP delete publishes no task event, and neither does this one.

use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use super::descriptors::{DELETE_TASK_BRIEF, DELETE_TASK_DESCRIPTION};
use super::write::DeleteTask;
use super::{Arguments, pool_failure, raised, scope, tool, write_failure};
use crate::close::envelope::archive_closed_plans;
use crate::closure::ClosureEvaluator;
use crate::write::WriteError;
use crate::write::claims::ClaimAuthorityRefusal;
use crate::write::crud::{self, DeleteMode, DeleteOutcomeKind, TaskDelete, WriteWithCloseError};

/// Python's `SANCTIONED_PATH` (`tasks/_authorization.py:24-26`).
const SANCTIONED_PATH: &str =
    "Message the owner via gobby-agents:send_message; claim_task if the claim is stale.";

pub(super) fn tools(
    pool: &Arc<Pool>,
    current_machine: Uuid,
    evaluator: Arc<dyn ClosureEvaluator>,
) -> Vec<ToolDefinition> {
    vec![tool::<DeleteTask, _, _>(
        pool,
        "delete_task",
        DELETE_TASK_DESCRIPTION,
        DELETE_TASK_BRIEF,
        move |pool, context, arguments| {
            let evaluator = Arc::clone(&evaluator);
            async move { delete_task(pool, current_machine, evaluator, context, arguments).await }
        },
    )]
}

/// The verified session or agent caller's own session and its project, or no session for a call
/// that carries none: no caller, an API key or an unconfined browser, with no session id, in the
/// dispatched project. Python lets such a call delete only unclaimed tasks. A daemon-owned or
/// bound caller, or a session id with no verified session behind it, is refused.
fn caller(context: &ToolContext) -> Result<(Option<Uuid>, &str), ToolError> {
    const UNVERIFIED: &str = "delete_task requires the verified session and project";
    match &context.caller {
        Some(
            ToolCaller::Session {
                session_id,
                project_id,
                ..
            }
            | ToolCaller::Agent {
                session_id,
                project_id,
                ..
            },
        ) => {
            if context.session_id.as_deref() != Some(session_id.as_str())
                || context.project_id.as_deref() != Some(project_id.as_str())
            {
                return Err(raised(UNVERIFIED));
            }
            let session = Uuid::parse_str(session_id).map_err(raised)?;
            Ok((Some(session), project_id))
        }
        None | Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. })
            if context.session_id.is_none() =>
        {
            let project = scope::context_project(context)
                .ok_or_else(|| raised("delete_task requires a project"))?;
            Ok((None, project))
        }
        _ => Err(raised(UNVERIFIED)),
    }
}

async fn delete_task(
    pool: Arc<Pool>,
    current_machine: Uuid,
    evaluator: Arc<dyn ClosureEvaluator>,
    context: ToolContext,
    arguments: Arguments<DeleteTask>,
) -> Result<Value, ToolError> {
    let (caller, project_id) = caller(&context)?;
    let project = Uuid::parse_str(project_id).map_err(raised)?;
    let reference = arguments
        .str("task_id")
        .ok_or_else(|| raised("task_id is required"))?;
    let task = {
        let client = pool.get().await.map_err(pool_failure)?;
        match scope::task_id(&client, &context, reference, Some(project_id)).await? {
            Ok(id) => Uuid::parse_str(&id).map_err(raised)?,
            Err(error) => return Ok(json!({"error": error})),
        }
    };
    let delete = TaskDelete {
        project_id: project,
        task_id: task,
        caller,
        mode: DeleteMode {
            cascade: arguments.bool("cascade").unwrap_or(false),
            unlink: arguments.bool("unlink").unwrap_or(false),
        },
        current_machine,
    };
    let outcome = match crud::delete_claimed(&pool, &delete, evaluator.as_ref()).await {
        Ok((outcome, vacated)) => {
            // Python archives the plans of the epics the walk closed after its commit
            // (`_close.py:223`).
            if let Some(vacated) = vacated {
                let machine = current_machine.to_string();
                archive_closed_plans(Arc::clone(&pool), vacated.closed, vacated.stamp, machine)
                    .await;
            }
            outcome
        }
        // A UUID resolves in any project, as Python's does; a task gone before its row lock
        // answers as a task that does not exist.
        Err(WriteWithCloseError::Write(WriteError::NotFound(_))) => {
            return Ok(json!({"error": format!("Task {reference} not found")}));
        }
        Err(WriteWithCloseError::Write(WriteError::Invalid(message))) => {
            return Ok(json!({"error": message}));
        }
        Err(WriteWithCloseError::Write(error)) => return Err(write_failure(error)),
        Err(error @ WriteWithCloseError::AfterCommit(_)) => return Err(raised(error)),
    };
    let task_ref = |seq: Option<i32>, id: Uuid| {
        seq.filter(|seq| *seq != 0)
            .map_or_else(|| id.to_string(), |seq| format!("#{seq}"))
    };
    let named = task_ref(outcome.seq, task);
    Ok(match outcome.kind {
        DeleteOutcomeKind::Deleted => {
            json!({"success": true, "ref": named, "deleted_task_id": task.to_string()})
        }
        DeleteOutcomeKind::Refused {
            task: member,
            seq,
            refusal: ClaimAuthorityRefusal::SessionRequired { owner },
        } => json!({
            "success": false,
            "status": "error",
            "error": format!(
                "Cannot delete_task: task {} is claimed by session '{owner}' and no session context is available.",
                task_ref(seq, member)
            ),
            "error_code": "SESSION_REQUIRED",
            "claimed_by": owner.to_string(),
        }),
        DeleteOutcomeKind::Refused {
            task: member,
            seq,
            refusal: ClaimAuthorityRefusal::ClaimedByOther { owner },
        } => json!({
            "success": false,
            "status": "error",
            "error": format!(
                "Cannot delete_task: task {} is claimed by session '{owner}'.",
                task_ref(seq, member)
            ),
            "error_code": "TASK_CLAIM_CONFLICT",
            "claimed_by": owner.to_string(),
            "message": SANCTIONED_PATH,
        }),
        DeleteOutcomeKind::HasChildren(message) => json!({
            "success": false,
            "error": "has_children",
            "message": message,
            "suggestion": format!("Use cascade=True to delete task {named} and all its subtasks."),
        }),
        DeleteOutcomeKind::HasDependents(message) => json!({
            "success": false,
            "error": "has_dependents",
            "message": message,
            "suggestion": format!(
                "Use cascade=True to delete task {named} and its dependents, or unlink=True to preserve dependent tasks."
            ),
        }),
    })
}
