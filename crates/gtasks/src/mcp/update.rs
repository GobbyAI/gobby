//! `update_task` for the calling session (`tasks/_crud.py:494-603`).
//!
//! The task and a new parent are locked, checked against the caller's mutation policy and
//! written in one transaction ([`update::update_checked_with_close`]); the parent an open task
//! leaves is evaluated after commit. Labels are refused until the labels pair. Python's
//! `targets_not_found` advisory is not answered (a declared difference).

use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use super::descriptors::{UPDATE_TASK_BRIEF, UPDATE_TASK_DESCRIPTION, UPDATE_TASK_SCHEMA};
use super::{Arguments, pool_failure, raised, recorded, scope, tool, write_failure};
use crate::closure::ClosureEvaluator;
use crate::write::WriteError;
use crate::write::crud::WriteWithCloseError;
use crate::write::update::{self, TaskPatch, UpdateCheck};

recorded!(UpdateTask, UPDATE_TASK_SCHEMA);

pub(super) fn tools(
    pool: &Arc<Pool>,
    current_machine: Uuid,
    evaluator: Arc<dyn ClosureEvaluator>,
) -> Vec<ToolDefinition> {
    // The policy judges the calling session on its own machine, as Python's does.
    let _ = current_machine;
    vec![tool::<UpdateTask, _, _>(
        pool,
        "update_task",
        UPDATE_TASK_DESCRIPTION,
        UPDATE_TASK_BRIEF,
        move |pool, context, arguments| {
            let evaluator = Arc::clone(&evaluator);
            async move { update_task(pool, evaluator, context, arguments).await }
        },
    )]
}

/// The session the mutation policy judges (`get_current_session_id`): the verified session or
/// agent caller's own. A call with no session id from no caller, an API key or an unconfined
/// browser runs no policy, as Python's sessionless call does. A session id the caller does not
/// verify, or a daemon-owned caller, is refused.
fn caller(context: &ToolContext) -> Result<Option<Uuid>, ToolError> {
    const UNVERIFIED: &str = "update_task requires the verified session and project";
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
            Uuid::parse_str(session_id).map(Some).map_err(raised)
        }
        None | Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. })
            if context.session_id.is_none() =>
        {
            Ok(None)
        }
        _ => Err(raised(UNVERIFIED)),
    }
}

fn text(arguments: &Arguments<UpdateTask>, key: &str) -> Option<String> {
    arguments.str(key).map(str::to_owned)
}

fn texts(arguments: &Arguments<UpdateTask>, key: &str) -> Option<Vec<String>> {
    arguments
        .strings(key)
        .map(|items| items.into_iter().map(str::to_owned).collect())
}

async fn update_task(
    pool: Arc<Pool>,
    evaluator: Arc<dyn ClosureEvaluator>,
    context: ToolContext,
    arguments: Arguments<UpdateTask>,
) -> Result<Value, ToolError> {
    if arguments.value("labels").is_some() {
        return Ok(json!({"error": "update_task cannot change labels yet."}));
    }
    let reference = arguments
        .str("task_id")
        .ok_or_else(|| raised("task_id is required"))?;
    let mut check = UpdateCheck::default();
    let (task, parent) = {
        let client = pool.get().await.map_err(pool_failure)?;
        let task = match scope::task_id(&client, &context, reference, None).await? {
            Ok(id) => id,
            Err(error) => return Ok(json!({"error": error})),
        };
        // Empty clears the parent. A reference that resolves to no task is answered after the
        // task's own checks, where Python answers it, so it travels with the update.
        let parent = match arguments.str("parent_task_id") {
            None => None,
            Some("") => Some(None),
            Some(parent) => match scope::task_id(&client, &context, parent, None).await? {
                Ok(id) => Some(Some(id)),
                Err(error) => {
                    check.parent_refusal =
                        Some(format!("Invalid parent_task_id '{parent}': {error}"));
                    None
                }
            },
        };
        (task, parent)
    };
    check.session = caller(&context)?;
    let patch = TaskPatch {
        title: text(&arguments, "title"),
        description: text(&arguments, "description").map(Some),
        parent_task_id: parent,
        priority: arguments.int("priority").map(Some),
        validation_criteria: text(&arguments, "validation_criteria").map(Some),
        category: text(&arguments, "category").map(Some),
        task_type: text(&arguments, "task_type").map(Some),
        implementation_domain: text(&arguments, "implementation_domain").map(Some),
        start_date: text(&arguments, "start_date"),
        due_date: text(&arguments, "due_date"),
        assigned_agent: text(&arguments, "assigned_agent"),
        additional_skills: texts(&arguments, "additional_skills"),
        escalation_reason: text(&arguments, "escalation_reason"),
        affected_files: texts(&arguments, "affected_files"),
    };
    match update::update_checked_with_close(&pool, &task, &patch, &check, evaluator.as_ref()).await
    {
        Ok(_) => Ok(json!({})),
        Err(WriteWithCloseError::Write(WriteError::NotFound(_))) => {
            Ok(json!({"error": format!("Task {reference} not found")}))
        }
        Err(WriteWithCloseError::Write(
            error @ (WriteError::Invalid(_)
            | WriteError::Protection(_)
            | WriteError::PolicyUnavailable(_)),
        )) => Ok(json!({"error": error.to_string()})),
        Err(WriteWithCloseError::Write(error)) => Err(write_failure(error)),
        Err(error @ WriteWithCloseError::AfterCommit(_)) => Err(raised(error)),
    }
}
