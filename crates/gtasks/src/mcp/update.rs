//! `update_task` for the calling session (`tasks/_crud.py:494-603`).
//!
//! The task and a new parent are locked, checked against the caller's mutation policy and
//! written in one transaction ([`update::update_checked_with_close`]); the parent an open task
//! leaves is evaluated after commit. Labels pass the caller's claim authority and the label
//! rules there too ([`crate::write::labels`]). Declared targets
//! are judged in the session's checkout (`_crud.py:597-609`), resolved and probed inside the
//! transaction after the parent checks: a refusal writes nothing, and the targets the checkout
//! lacks are answered as `targets_not_found`.

use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use super::descriptors::{UPDATE_TASK_BRIEF, UPDATE_TASK_DESCRIPTION, UPDATE_TASK_SCHEMA};
use super::labels::refusal_answer;
use super::{Arguments, pool_failure, raised, recorded, scope, tool, write_failure};
use crate::close::envelope::archive_closed_plans;
use crate::closure::ClosureEvaluator;
use crate::targets::{TargetCheck, declared_targets};
use crate::write::WriteError;
use crate::write::crud::WriteWithCloseError;
use crate::write::labels::LabelRefusal;
use crate::write::update::{self, TaskPatch, UpdateCheck, Updated};

recorded!(UpdateTask, UPDATE_TASK_SCHEMA);

pub(super) fn tools(
    pool: &Arc<Pool>,
    current_machine: Uuid,
    evaluator: Arc<dyn ClosureEvaluator>,
) -> Vec<ToolDefinition> {
    // The policy judges the calling session on its own machine, as Python's does; the target
    // check refuses a session of another machine and judges a sessionless call on this one.
    vec![tool::<UpdateTask, _, _>(
        pool,
        "update_task",
        UPDATE_TASK_DESCRIPTION,
        UPDATE_TASK_BRIEF,
        move |pool, context, arguments| {
            let evaluator = Arc::clone(&evaluator);
            async move { update_task(pool, evaluator, current_machine, context, arguments).await }
        },
    )]
}

/// The session a call speaks for, as Python's proxy admits it before the tool body
/// (`_caller_session_refusal` and `_speaks_for_caller`, `mcp_proxy/server.py:435-500`). Each
/// tool family maps it to its own existing answer.
pub(super) enum Speaker {
    /// A session or agent bearer's own session, or the stored session an operator names.
    Session(Uuid),
    /// No session is named: an operator's key or browser, or no caller at all.
    Sessionless,
    /// Daemon-owned execution, or no caller naming a session. Python's daemon speaks for any
    /// session; native refuses it (D1).
    Unbound,
}

/// Admit `context`'s caller for `tool`, before any task lookup.
///
/// - A session or agent bearer speaks only for its own session, in its own project.
/// - An API key or unconfined browser is Python's operator principal
///   (`auth_service.py:581-598`) and speaks for any stored session it names, in any project
///   and on any machine (ruling 50). A named session no row holds is refused with Python's
///   text (`server.py:442-446`).
pub(super) async fn speaker(
    pool: &Pool,
    context: &ToolContext,
    tool: &str,
) -> Result<Speaker, ToolError> {
    let unverified = || raised(format!("{tool} requires the verified session and project"));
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
                return Err(unverified());
            }
            Uuid::parse_str(session_id)
                .map(Speaker::Session)
                .map_err(raised)
        }
        None | Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. })
            if context.session_id.is_none() =>
        {
            Ok(Speaker::Sessionless)
        }
        Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. }) => {
            let named = context.session_id.as_deref().unwrap_or_default();
            let Some(session) = stored_session(pool, named).await? else {
                return Err(raised(format!(
                    "session_id '{named}' not found. \
                     Use a session UUID, <project>#N, or local #N reference."
                )));
            };
            if context.project_id.is_none() {
                return Err(unverified());
            }
            Ok(Speaker::Session(session))
        }
        None | Some(ToolCaller::DaemonOwned { .. }) => Ok(Speaker::Unbound),
    }
}

/// The stored session `named` is, if a row holds it.
pub(super) async fn stored_session(pool: &Pool, named: &str) -> Result<Option<Uuid>, ToolError> {
    let Ok(session) = Uuid::parse_str(named) else {
        return Ok(None);
    };
    let client = pool.get().await.map_err(pool_failure)?;
    let row = client
        .query_opt("SELECT 1 FROM sessions WHERE id = $1", &[&session])
        .await
        .map_err(raised)?;
    Ok(row.map(|_| session))
}

/// The session the mutation policy judges (`get_current_session_id`): the session the caller
/// speaks for. A sessionless call runs no policy, as Python's does. A daemon-owned caller, or
/// no caller naming a session, is refused.
pub(super) async fn caller(
    pool: &Pool,
    context: &ToolContext,
    tool: &str,
) -> Result<Option<Uuid>, ToolError> {
    match speaker(pool, context, tool).await? {
        Speaker::Session(session) => Ok(Some(session)),
        Speaker::Sessionless => Ok(None),
        Speaker::Unbound => Err(raised(format!(
            "{tool} requires the verified session and project"
        ))),
    }
}

/// The project of the call [`caller`] verified, in which the claim authority judges the
/// caller's claim grant (`is_operator_coordinator`), as the annotation tools pass it.
pub(super) fn caller_project(context: &ToolContext) -> Result<Option<Uuid>, ToolError> {
    scope::context_project(context)
        .map(Uuid::parse_str)
        .transpose()
        .map_err(raised)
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
    current_machine: Uuid,
    context: ToolContext,
    arguments: Arguments<UpdateTask>,
) -> Result<Value, ToolError> {
    // Python admits the caller in the proxy, before the tool body reads any task (ruling
    // a94fd45f): a refused caller learns nothing about which tasks exist.
    let session = caller(&pool, &context, "update_task").await?;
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
    check.session = session;
    check.label_tool = Some(current_machine);
    check.caller_project = caller_project(&context)?;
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
        labels: texts(&arguments, "labels"),
    };
    let declared = declared_targets(
        patch.description.as_ref().and_then(Option::as_deref),
        patch.affected_files.as_deref(),
    );
    check.targets = (!declared.is_empty()).then_some(TargetCheck {
        targets: declared,
        current_machine,
    });
    let updated =
        update::update_checked_with_close(&pool, &task, &patch, &check, evaluator.as_ref()).await;
    let updated = match updated {
        Ok((updated, vacated)) => {
            // Python archives the plans of the epics the walk closed after its commit
            // (`_close.py:223`).
            if let Some(vacated) = vacated {
                let machine = current_machine.to_string();
                archive_closed_plans(Arc::clone(&pool), vacated.closed, vacated.stamp, machine)
                    .await;
            }
            Ok(updated)
        }
        Err(error) => Err(error),
    };
    match updated {
        Ok(Updated {
            targets_not_found, ..
        }) if targets_not_found.is_empty() => Ok(json!({})),
        Ok(Updated {
            targets_not_found, ..
        }) => Ok(json!({"targets_not_found": targets_not_found})),
        Err(WriteWithCloseError::Write(WriteError::Checkout(refusal))) => Ok(refusal.answer()),
        // Storage's removal refusal is the tool's caught `ValueError` (`_crud.py:610-613`).
        Err(WriteWithCloseError::Write(WriteError::Label(LabelRefusal::Unresolved(message)))) => {
            Err(raised(message))
        }
        Err(WriteWithCloseError::Write(WriteError::Label(refusal))) => {
            Ok(refusal_answer("update_task labels", &refusal))
        }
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
