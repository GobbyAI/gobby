//! The `gobby-tasks` writes (`tasks/_crud.py:334`, `tasks/_lifecycle_delete.py:69`,
//! `task_dependencies.py:61-132`).
//!
//! The two dependency tools check no caller in Python, so they run natively. `create_task` and
//! `delete_task` act for the calling session (its project, claim and authority checks), and
//! no native source of caller provenance has landed yet: each refuses the whole call here and
//! names that wait rather than run a subset of Python's checks. Their dormant candidates
//! ([`super::create`], [`super::delete`]) replace them at activation.
//!
//! The four operator extensions on `gobby-tasks-ops` (doctor, stats, validation history,
//! restore) have no Python MCP equivalent and are composed by no production listing.

use std::sync::Arc;

use gobby_core::domain_error::DomainErrorClass;
use gobby_core::family::FramePublisher;
use gobby_core::gobby_home;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use super::descriptors::*;
use super::{Arguments, pool_failure, raised, recorded, scope, tool, write_failure};
use crate::write::backup::{self, BackupFile};
use crate::write::claim_transfer::CheckoutProbe;
use crate::write::claims::SessionActivity;
use crate::write::dependencies::{self, DependencyType};
use crate::write::{WriteError, claims, ops};

recorded!(ClaimTask, CLAIM_TASK_SCHEMA);
recorded!(LinkTaskToSession, LINK_TASK_TO_SESSION_SCHEMA);
recorded!(ReopenTask, REOPEN_TASK_SCHEMA);
recorded!(EscalateTask, ESCALATE_TASK_SCHEMA);
recorded!(DeEscalateTask, DE_ESCALATE_TASK_SCHEMA);
recorded!(CreateTask, CREATE_TASK_SCHEMA);
recorded!(DeleteTask, DELETE_TASK_SCHEMA);
recorded!(AddDependency, ADD_DEPENDENCY_SCHEMA);
recorded!(RemoveDependency, REMOVE_DEPENDENCY_SCHEMA);
recorded!(DoctorTasks, DOCTOR_TASKS_SCHEMA);
recorded!(GetTaskStats, GET_TASK_STATS_SCHEMA);
recorded!(GetValidationHistory, GET_VALIDATION_HISTORY_SCHEMA);
recorded!(RestoreTasks, RESTORE_TASKS_SCHEMA);
recorded!(BackupTasks, BACKUP_TASKS_SCHEMA);

/// The refusal of a write that needs the caller's session.
const CALLER_WAIT: &str = "waits on S1 caller provenance: the native daemon cannot yet \
                           establish the calling session, so this write stays with Python";

/// `doctor_tasks`, an operator extension on `gobby-tasks-ops`.
pub(super) fn doctor(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<DoctorTasks, _, _>(
        pool,
        "doctor_tasks",
        DOCTOR_TASKS_DESCRIPTION,
        DOCTOR_TASKS_BRIEF,
        doctor_tasks,
    )]
}

/// `get_task_stats`, an operator extension on `gobby-tasks-ops`.
pub(super) fn stats(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<GetTaskStats, _, _>(
        pool,
        "get_task_stats",
        GET_TASK_STATS_DESCRIPTION,
        GET_TASK_STATS_BRIEF,
        get_task_stats,
    )]
}

/// `get_validation_history`, an operator extension on `gobby-tasks-ops`.
pub(super) fn validation_history(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<GetValidationHistory, _, _>(
        pool,
        "get_validation_history",
        GET_VALIDATION_HISTORY_DESCRIPTION,
        GET_VALIDATION_HISTORY_BRIEF,
        get_validation_history,
    )]
}

/// `restore_tasks`, an operator extension on `gobby-tasks-ops`.
pub(super) fn restore(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<RestoreTasks, _, _>(
        pool,
        "restore_tasks",
        RESTORE_TASKS_DESCRIPTION,
        RESTORE_TASKS_BRIEF,
        restore_tasks,
    )]
}

/// `backup_tasks` (`tasks/_backup.py:17-35`): the calling session's project, on its
/// default hub path. Python checks no caller here.
pub(super) fn backup(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<BackupTasks, _, _>(
        pool,
        "backup_tasks",
        BACKUP_TASKS_DESCRIPTION,
        BACKUP_TASKS_BRIEF,
        backup_tasks,
    )]
}

/// The refusal of an operator tool to any other caller.
const OPERATOR_ONLY: &str = "this task operation is restricted to the operator";

/// Admits only the operator: a sessionless call from an API key, the bootstrap key included,
/// or an unconfined browser session. A context that carries a session id resolves to the
/// session, never the operator (plan 5.1.15). Sessions, agents and daemon-owned callers, and
/// a call with no verified caller, are refused as `forbidden` before anything is read.
fn operator_entitled(context: &ToolContext) -> Result<(), ToolError> {
    match (&context.session_id, &context.caller) {
        (None, Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. })) => Ok(()),
        _ => Err(ToolError::Failed {
            code: DomainErrorClass::Forbidden.as_str().to_owned(),
            message: OPERATOR_ONLY.to_owned(),
        }),
    }
}

fn failure(error: impl std::fmt::Display) -> Value {
    json!({"success": false, "error": error.to_string()})
}

async fn backup_tasks(
    pool: Arc<Pool>,
    context: ToolContext,
    _: Arguments<BackupTasks>,
) -> Result<Value, ToolError> {
    let Some(project) = scope::context_project(&context) else {
        return Ok(failure(
            "project_id is required when backup_path is not provided",
        ));
    };
    let project = Uuid::parse_str(project).map_err(raised)?;
    let home = gobby_home().map_err(raised)?;
    match backup::backup(&pool, &home, project, BackupFile::Default).await {
        Ok(count) => Ok(json!({"success": true, "backed_up": count})),
        Err(error @ WriteError::Backup(_)) => Ok(failure(error)),
        Err(error) => Err(raised(error)),
    }
}

async fn doctor_tasks(
    pool: Arc<Pool>,
    context: ToolContext,
    _: Arguments<DoctorTasks>,
) -> Result<Value, ToolError> {
    operator_entitled(&context)?;
    let report = ops::doctor(&pool).await.map_err(raised)?;
    Ok(json!({
        "success": report.is_clean(),
        "orphan_dependencies": report.orphan_dependencies,
        "invalid_projects": report.invalid_projects,
        "cycles": report.cycles,
    }))
}

/// The project a `{project}` argument names, or the failure answer.
async fn named_project<R>(
    pool: &Pool,
    arguments: &Arguments<R>,
) -> Result<Result<Uuid, Value>, ToolError> {
    let reference = arguments.str("project").unwrap_or_default();
    let client = pool.get().await.map_err(raised)?;
    match scope::project_by_ref(&client, reference).await? {
        Some(id) => Ok(Ok(Uuid::parse_str(&id).map_err(raised)?)),
        None => Ok(Err(failure(format!("Project not found: {reference}")))),
    }
}

async fn get_task_stats(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<GetTaskStats>,
) -> Result<Value, ToolError> {
    operator_entitled(&context)?;
    match named_project(&pool, &arguments).await? {
        Ok(project) => ops::task_stats(&pool, project).await.map_err(raised),
        Err(failure) => Ok(failure),
    }
}

async fn get_validation_history(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<GetValidationHistory>,
) -> Result<Value, ToolError> {
    operator_entitled(&context)?;
    let reference = arguments.str("task_id").unwrap_or_default();
    let client = pool.get().await.map_err(raised)?;
    let Ok(task_id) = scope::task_id(&client, &context, reference, None).await? else {
        return Err(raised(WriteError::NotFound(reference.to_owned())));
    };
    drop(client);
    ops::validation_history(&pool, &task_id)
        .await
        .map_err(raised)
}

async fn restore_tasks(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<RestoreTasks>,
) -> Result<Value, ToolError> {
    operator_entitled(&context)?;
    let project = match named_project(&pool, &arguments).await? {
        Ok(project) => project,
        Err(failure) => return Ok(failure),
    };
    let home = gobby_home().map_err(raised)?;
    let count = backup::restore(&pool, &home, project, BackupFile::Default)
        .await
        .map_err(raised)?;
    Ok(json!({"success": true, "restored": count}))
}

pub(super) fn crud(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<CreateTask, _, _>(
        pool,
        "create_task",
        CREATE_TASK_DESCRIPTION,
        CREATE_TASK_BRIEF,
        |_, _, _| async { Err::<Value, _>(raised(format!("create_task {CALLER_WAIT}"))) },
    )]
}

pub(super) fn lifecycle(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<DeleteTask, _, _>(
        pool,
        "delete_task",
        DELETE_TASK_DESCRIPTION,
        DELETE_TASK_BRIEF,
        |_, _, _| async { Err::<Value, _>(raised(format!("delete_task {CALLER_WAIT}"))) },
    )]
}

pub(super) fn claim_candidate(
    pool: &Arc<Pool>,
    current_machine: Uuid,
    publisher: Option<Arc<dyn FramePublisher>>,
    probe: Option<Arc<dyn CheckoutProbe>>,
    activity: Option<Arc<dyn SessionActivity>>,
) -> Vec<ToolDefinition> {
    let escalate_publisher = publisher.clone();
    let claim_probe = probe.clone();
    let mut tools = vec![
        tool::<ClaimTask, _, _>(
            pool,
            "claim_task",
            CLAIM_TASK_DESCRIPTION,
            CLAIM_TASK_BRIEF,
            move |pool, context, args| {
                claim_task(pool, activity.clone(), claim_probe.clone(), context, args)
            },
        ),
        tool::<LinkTaskToSession, _, _>(
            pool,
            "link_task_to_session",
            LINK_TASK_TO_SESSION_DESCRIPTION,
            LINK_TASK_TO_SESSION_BRIEF,
            move |pool, context, args| link_task_to_session(pool, current_machine, context, args),
        ),
        tool::<ReopenTask, _, _>(
            pool,
            "reopen_task",
            REOPEN_TASK_DESCRIPTION,
            REOPEN_TASK_BRIEF,
            move |pool, context, args| reopen_task(pool, current_machine, context, args),
        ),
        tool::<EscalateTask, _, _>(
            pool,
            "escalate_task",
            ESCALATE_TASK_DESCRIPTION,
            ESCALATE_TASK_BRIEF,
            move |pool, context, args: Arguments<EscalateTask>| {
                let publisher = escalate_publisher.clone();
                async move {
                    let call = (args.str("task_id"), args.str("reason"));
                    let direction = Direction::Escalate;
                    escalation(pool, current_machine, context, call, direction, publisher).await
                }
            },
        ),
        tool::<DeEscalateTask, _, _>(
            pool,
            "de_escalate_task",
            DE_ESCALATE_TASK_DESCRIPTION,
            DE_ESCALATE_TASK_BRIEF,
            move |pool, context, args: Arguments<DeEscalateTask>| {
                let publisher = publisher.clone();
                async move {
                    let call = (args.str("task_id"), args.str("reason"));
                    let direction = Direction::DeEscalate;
                    escalation(pool, current_machine, context, call, direction, publisher).await
                }
            },
        ),
    ];
    tools.extend(super::claim_transfer::tools(pool, current_machine, probe));
    tools.extend(super::delegate::tools(pool));
    tools
}

/// `confirm_claiming_session_activity` (`tasks/_claim_activity.py:15-37`). With no writer bound no
/// session can be marked active.
pub(super) async fn confirm_activity(
    activity: Option<&dyn SessionActivity>,
    session: Uuid,
    project: Uuid,
) -> bool {
    match activity {
        Some(activity) => activity.confirm(session, project).await,
        None => false,
    }
}

/// The answer when the session's pending edits changed while a claim read them
/// (`WriteError::PendingEditsChanged`). Python reads them under its lock and has no such refusal.
pub(super) fn pending_edits_changed() -> Value {
    task_error(
        WriteError::PendingEditsChanged.to_string(),
        "PENDING_EDITS_CHANGED",
    )
}

/// `claim_task` (`tasks/_lifecycle_claim.py:58-221`).
async fn claim_task(
    pool: Arc<Pool>,
    activity: Option<Arc<dyn SessionActivity>>,
    probe: Option<Arc<dyn CheckoutProbe>>,
    context: ToolContext,
    arguments: Arguments<ClaimTask>,
) -> Result<Value, ToolError> {
    let Some(ToolCaller::Session {
        session_id,
        project_id,
        ..
    }) = &context.caller
    else {
        return Err(raised("claim_task requires a verified session"));
    };
    if context.session_id.as_deref() != Some(session_id.as_str())
        || context.project_id.as_deref() != Some(project_id.as_str())
    {
        return Err(raised(
            "claim_task requires the verified session and project",
        ));
    }
    let session_id = Uuid::parse_str(session_id).map_err(|_| raised("Invalid claim session"))?;
    let project_id = Uuid::parse_str(project_id).map_err(|_| raised("Invalid claim project"))?;
    let reference = arguments
        .str("task_id")
        .ok_or_else(|| raised("task_id is required"))?;
    // The connection is returned before the activity write takes its own.
    let (task_id, task_project) = {
        let client = pool.get().await.map_err(pool_failure)?;
        let own = project_id.to_string();
        let task_id = match scope::task_id(&client, &context, reference, Some(&own)).await? {
            Ok(id) => Uuid::parse_str(&id).map_err(raised)?,
            // Python's `TaskNotFoundError` from a project-scoped reference, else a `ValueError`.
            Err(error) if crate::detail::is_scoped_reference(reference) => {
                return Ok(task_error(error, "TASK_NOT_FOUND"));
            }
            Err(error) => return Ok(json!({"error": error})),
        };
        let row = client
            .query_opt("SELECT project_id FROM tasks WHERE id = $1", &[&task_id])
            .await
            .map_err(raised)?;
        let Some(row) = row else {
            return Ok(task_error(
                format!("Task {reference} not found"),
                "TASK_NOT_FOUND",
            ));
        };
        let project: Option<Uuid> = row.try_get(0).map_err(raised)?;
        (task_id, project)
    };
    // Refused before the session is touched; the claim transaction checks the project again
    // under the row lock.
    if task_project != Some(project_id) {
        return Ok(json!({
            "error": "Cannot claim a task from a different project",
            "task_project": task_project.map(|project| project.to_string()),
            "session_project": project_id.to_string(),
        }));
    }
    if !confirm_activity(activity.as_deref(), session_id, project_id).await {
        let mut answer = task_error(
            "Current session could not be marked active; task was not claimed",
            "SESSION_INACTIVE",
        );
        answer["session_id"] = json!(session_id.to_string());
        return Ok(answer);
    }
    let claim = claims::SessionClaim {
        task: task_id,
        session: session_id,
        project: project_id,
        force: arguments.bool("force").unwrap_or(false),
    };
    let claimed = match claims::claim_for_session(&pool, &claim, probe.as_deref()).await {
        Ok(claimed) => claimed,
        Err(error @ WriteError::TaskClosed(_)) => {
            return Ok(task_error(error.to_string(), "TASK_CLOSED"));
        }
        Err(WriteError::AlreadyClaimed { claimed_by, .. }) => {
            let mut answer = task_error(
                "Task already claimed by another session",
                "TASK_CLAIM_CONFLICT",
            );
            answer["claimed_by"] = json!(claimed_by);
            answer["message"] = json!(format!(
                "Task is already claimed by session '{claimed_by}'. Use force=True to override."
            ));
            return Ok(answer);
        }
        Err(WriteError::PendingEditsChanged) => return Ok(pending_edits_changed()),
        Err(error) => return Err(write_failure(error)),
    };
    let task = claimed.task;
    let reference = match task["seq_num"].as_i64() {
        Some(seq) if seq != 0 => format!("#{seq}"),
        _ => task_id.to_string(),
    };
    let mut answer = json!({
        "task_id": task_id.to_string(),
        "ref": reference,
        "title": task["title"],
        "review_fail_count": task["review_fail_count"],
    });
    if claimed.already_selected {
        answer["already_claimed"] = json!(true);
        answer["message"] = json!(format!(
            "Task {reference} is selected. Use claim_task to select another owned task."
        ));
    }
    Ok(answer)
}

pub(super) fn dependency(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![
        tool::<AddDependency, _, _>(
            pool,
            "add_dependency",
            ADD_DEPENDENCY_DESCRIPTION,
            ADD_DEPENDENCY_BRIEF,
            add_dependency,
        ),
        tool::<RemoveDependency, _, _>(
            pool,
            "remove_dependency",
            REMOVE_DEPENDENCY_DESCRIPTION,
            REMOVE_DEPENDENCY_BRIEF,
            remove_dependency,
        ),
    ]
}

/// Both ends resolved as `resolve_task_id_for_mcp` resolves them, or the tool's `error`.
async fn endpoints<R>(
    pool: &Pool,
    context: &ToolContext,
    arguments: &Arguments<R>,
) -> Result<Result<(String, String), Value>, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let mut ids = Vec::with_capacity(2);
    for key in ["task_id", "depends_on"] {
        let reference = arguments.str(key).unwrap_or_default();
        match scope::task_id(&client, context, reference, None).await? {
            Ok(id) => ids.push(id),
            Err(error) => return Ok(Err(json!({"error": format!("Invalid {key}: {error}")}))),
        }
    }
    let depends_on = ids.pop().unwrap_or_default();
    let task_id = ids.pop().unwrap_or_default();
    Ok(Ok((task_id, depends_on)))
}

async fn add_dependency(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<AddDependency>,
) -> Result<Value, ToolError> {
    let (task_id, depends_on) = match endpoints(&pool, &context, &arguments).await? {
        Ok(ends) => ends,
        Err(error) => return Ok(error),
    };
    let dep_type = match arguments.str("dep_type") {
        Some("related") => DependencyType::Related,
        Some("discovered-from") => DependencyType::DiscoveredFrom,
        _ => DependencyType::Blocks,
    };
    match dependencies::add_dependency(&pool, &task_id, &depends_on, dep_type).await {
        Ok(_) => Ok(json!({
            "added": true,
            "task_id": task_id,
            "depends_on": depends_on,
            "dep_type": dep_type.as_str(),
        })),
        // Python's `ValueError`; a cycle (`DependencyCycleError`) and a failed write raise.
        Err(error @ (WriteError::SelfDependency | WriteError::Invalid(_))) => {
            Ok(json!({"error": error.to_string()}))
        }
        Err(error) => Err(write_failure(error)),
    }
}

async fn remove_dependency(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<RemoveDependency>,
) -> Result<Value, ToolError> {
    let (task_id, depends_on) = match endpoints(&pool, &context, &arguments).await? {
        Ok(ends) => ends,
        Err(error) => return Ok(error),
    };
    // Python answers `removed: true` whether or not an edge was deleted.
    dependencies::remove_dependency(&pool, &task_id, &depends_on, DependencyType::Blocks)
        .await
        .map_err(write_failure)?;
    Ok(json!({"removed": true, "task_id": task_id, "depends_on": depends_on}))
}

/// `reopen_task` (`_lifecycle_status.py:47-117`). Python answers a refused reopen with its bare
/// `{"error": ...}` mapping.
async fn reopen_task(
    pool: Arc<Pool>,
    current_machine: Uuid,
    context: ToolContext,
    arguments: Arguments<ReopenTask>,
) -> Result<Value, ToolError> {
    let Some(ToolCaller::Session {
        session_id,
        project_id,
        ..
    }) = &context.caller
    else {
        return Ok(json!({
            "success": false,
            "status": "error",
            "error": "No session context available. Ensure session_id is set.",
            "error_code": "SESSION_REQUIRED",
        }));
    };
    if context.session_id.as_deref() != Some(session_id.as_str())
        || context.project_id.as_deref() != Some(project_id.as_str())
    {
        return Err(raised(
            "reopen_task requires the verified session and project",
        ));
    }
    let caller = Uuid::parse_str(session_id).map_err(raised)?;
    let project = Uuid::parse_str(project_id).map_err(raised)?;
    let reference = arguments
        .str("task_id")
        .ok_or_else(|| raised("task_id is required"))?;
    let task = {
        let client = pool.get().await.map_err(pool_failure)?;
        match scope::task_id(&client, &context, reference, Some(project_id)).await? {
            Ok(id) => Uuid::parse_str(&id).map_err(raised)?,
            Err(error) => return Ok(json!({"error": error.to_string()})),
        }
    };
    let reopen = claims::TaskReopen {
        project_id: project,
        task_id: task,
        caller,
        reason: arguments.str("reason"),
        current_machine,
    };
    match claims::reopen_claimed(&pool, &reopen).await {
        Ok(claims::ReopenOutcome::Reopened) => Ok(json!({})),
        Ok(claims::ReopenOutcome::ClaimConflict { owner, seq }) => {
            let task_ref = seq.map_or_else(|| task.to_string(), |seq| format!("#{seq}"));
            Ok(json!({
                "success": false,
                "status": "error",
                "error": format!("Cannot reopen_task: task {task_ref} is claimed by session '{owner}'."),
                "error_code": "TASK_CLAIM_CONFLICT",
                "claimed_by": owner.to_string(),
                "message": "Message the owner via gobby-agents:send_message; claim_task if the claim is stale.",
            }))
        }
        Err(WriteError::NotFound(_)) => Ok(json!({"error": format!("Task {reference} not found")})),
        Err(WriteError::Invalid(message)) => Ok(json!({"error": message})),
        Err(error) => Err(write_failure(error)),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Direction {
    Escalate,
    DeEscalate,
}

impl Direction {
    fn tool(self) -> &'static str {
        match self {
            Self::Escalate => "escalate_task",
            Self::DeEscalate => "de_escalate_task",
        }
    }
}

/// Python's `task_error` (`tasks/_errors.py:19-27`).
pub(super) fn task_error(error: impl Into<String>, code: &str) -> Value {
    json!({"success": false, "status": "error", "error": error.into(), "error_code": code})
}

/// `escalate_task` and `de_escalate_task` (`_lifecycle_status.py:140-345`). The parent-session
/// notice Python broadcasts after a transition has no native seam yet.
async fn escalation(
    pool: Arc<Pool>,
    current_machine: Uuid,
    context: ToolContext,
    (reference, reason): (Option<&str>, Option<&str>),
    direction: Direction,
    publisher: Option<Arc<dyn FramePublisher>>,
) -> Result<Value, ToolError> {
    let tool = direction.tool();
    let Some(ToolCaller::Session {
        session_id,
        project_id,
        ..
    }) = &context.caller
    else {
        return Ok(task_error(
            "No session context available. Ensure session_id is set.",
            "SESSION_REQUIRED",
        ));
    };
    if context.session_id.as_deref() != Some(session_id.as_str())
        || context.project_id.as_deref() != Some(project_id.as_str())
    {
        return Err(raised(format!(
            "{tool} requires the verified session and project"
        )));
    }
    let caller = Uuid::parse_str(session_id).map_err(raised)?;
    let project = Uuid::parse_str(project_id).map_err(raised)?;
    let reference = reference.ok_or_else(|| raised("task_id is required"))?;
    let reason = reason.ok_or_else(|| raised("reason is required"))?;
    let resolved = {
        let client = pool.get().await.map_err(pool_failure)?;
        scope::task_id(&client, &context, reference, Some(project_id)).await?
    };
    // Python's `TaskNotFoundError` from a project-scoped reference, else a `ValueError`.
    let unresolved = |error: String| {
        let error = match direction {
            Direction::Escalate => error,
            Direction::DeEscalate => format!("Invalid task_id: {error}"),
        };
        if crate::detail::is_scoped_reference(reference) {
            task_error(error, "TASK_NOT_FOUND")
        } else {
            json!({"error": error})
        }
    };
    let task = match resolved {
        Ok(id) => Uuid::parse_str(&id).map_err(raised)?,
        Err(error) => return Ok(unresolved(error)),
    };
    let escalation = claims::TaskEscalation {
        project_id: project,
        task_id: task,
        caller,
        reason,
        current_machine,
    };
    let outcome = match direction {
        Direction::Escalate => claims::escalate_claimed(&pool, &escalation).await,
        Direction::DeEscalate => claims::de_escalate_claimed(&pool, &escalation).await,
    };
    let task_ref = |seq: Option<i32>| seq.map_or_else(|| task.to_string(), |seq| format!("#{seq}"));
    match outcome {
        Ok(claims::EscalationOutcome::Applied(notice)) => {
            if let Some(publisher) = &publisher {
                notify_parent(&pool, publisher.as_ref(), task, notice).await;
            }
            Ok(json!({}))
        }
        Ok(claims::EscalationOutcome::ClaimReleased) => Ok(json!({})),
        Ok(claims::EscalationOutcome::ClaimConflict { owner, seq }) => Ok(json!({
            "success": false,
            "status": "error",
            "error": format!("Cannot {tool}: task {} is claimed by session '{owner}'.", task_ref(seq)),
            "error_code": "TASK_CLAIM_CONFLICT",
            "claimed_by": owner.to_string(),
            "message": "Message the owner via gobby-agents:send_message; claim_task if the claim is stale.",
        })),
        Ok(claims::EscalationOutcome::State { state, seq }) => {
            // `_state_error` (`_lifecycle_status.py:29-35`).
            let code = if state == "closed" {
                "TASK_CLOSED"
            } else {
                "TASK_INVALID_STATUS"
            };
            Ok(task_error(
                match direction {
                    Direction::Escalate if state == "closed" => {
                        format!("Cannot escalate task in state '{state}'.")
                    }
                    Direction::Escalate => {
                        let task_ref = task_ref(seq);
                        format!(
                            "Cannot escalate task {task_ref}: it is already escalated and this \
                             session does not hold its claim. Use de_escalate_task(task_id=\
                             \"{task_ref}\", reason=\"<why it can resume>\") to resume it."
                        )
                    }
                    Direction::DeEscalate => {
                        format!("Task {reference} is not escalated (current state: {state})")
                    }
                },
                code,
            ))
        }
        // A UUID resolves in any project, as Python's does; a task gone before its row lock
        // answers as the resolver answers a UUID that names no task.
        Err(WriteError::NotFound(_)) => Ok(unresolved(format!("Task {reference} not found"))),
        Err(error) => Err(write_failure(error)),
    }
}

/// `notify_parent_on_task_state_change` (`tasks/_notifications.py:17-75`) once the transition
/// committed: the parent session of the task's newest pending or running agent run gets a
/// `task_progress` frame. Python's notice is best effort, so any failure sends nothing.
pub(crate) async fn notify_parent(
    pool: &Pool,
    publisher: &dyn FramePublisher,
    task: Uuid,
    notice: claims::ParentNotice,
) {
    let Ok(client) = pool.get().await else {
        return;
    };
    let Ok(Some(row)) = client
        .query_opt(
            "SELECT id::text, parent_session_id::text FROM agent_runs
             WHERE task_id = $1 AND status IN ('pending', 'running')
             ORDER BY created_at DESC LIMIT 1",
            &[&task],
        )
        .await
    else {
        return;
    };
    drop(client);
    let (Ok(run), Ok(Some(parent))) = (
        row.try_get::<_, String>(0),
        row.try_get::<_, Option<String>>(1),
    ) else {
        return;
    };
    let mut frame = json!({
        "type": "task_event",
        "event": "task_progress",
        "task_id": task.to_string(),
        "timestamp": crate::model::isoformat(chrono::Utc::now()),
        "state": notice.state,
        "ref": notice.reference,
        "parent_session_id": parent,
        "run_id": run,
    });
    if let Some(event_id) = notice.event_id {
        frame["event_id"] = json!(event_id);
    }
    let _refused = publisher.publish_frames(&frame, vec![frame.to_string()]);
}

async fn link_task_to_session(
    pool: Arc<Pool>,
    current_machine: Uuid,
    context: ToolContext,
    arguments: Arguments<LinkTaskToSession>,
) -> Result<Value, ToolError> {
    let target_ref = arguments.str("session_id");
    let Some(ToolCaller::Session {
        session_id,
        project_id,
        ..
    }) = &context.caller
    else {
        return Ok(if target_ref.is_some() {
            json!({
                "success": false,
                "status": "error",
                "error": "No session context available to verify an explicit session_id. Ensure session_id is set.",
                "error_code": "SESSION_REQUIRED",
            })
        } else {
            failure("No session context available. Ensure session_id is set.")
        });
    };
    if context.session_id.as_deref() != Some(session_id.as_str())
        || context.project_id.as_deref() != Some(project_id.as_str())
    {
        return Err(raised(
            "link_task_to_session requires the verified session and project",
        ));
    }
    let action = arguments.str("action").unwrap_or("worked_on");
    let caller = Uuid::parse_str(session_id).map_err(raised)?;
    let project = Uuid::parse_str(project_id).map_err(raised)?;
    let reference = arguments
        .str("task_id")
        .ok_or_else(|| raised("task_id is required"))?;
    let (task, target) = {
        let client = pool.get().await.map_err(pool_failure)?;
        let task = match scope::task_id(&client, &context, reference, Some(project_id)).await? {
            Ok(id) => Uuid::parse_str(&id).map_err(raised)?,
            Err(error) => return Ok(failure(error)),
        };
        // An unresolved session is refused only after the claim check, as Python refuses it.
        let target = match target_ref {
            Some(reference) => match scope::session_id(&client, &context, reference).await? {
                Ok(id) => Ok(Uuid::parse_str(&id).map_err(raised)?),
                Err(error) => Err(format!("Invalid session_id '{reference}': {error}")),
            },
            None => Ok(caller),
        };
        (task, target)
    };
    let link = claims::TaskSessionLink {
        project_id: project,
        task_id: task,
        caller,
        target: target.as_ref().ok().copied(),
        action,
        current_machine,
    };
    match claims::link_task(&pool, &link).await {
        Ok(claims::LinkOutcome::Linked) => Ok(json!({})),
        Ok(claims::LinkOutcome::InvalidTarget) => match target {
            Err(message) => Ok(failure(message)),
            Ok(_) => Err(raised("link_task_to_session refused a resolved session")),
        },
        Ok(claims::LinkOutcome::TargetConflict { target }) => {
            let reference = target_ref.unwrap_or(session_id);
            Ok(json!({
                "success": false,
                "status": "error",
                "error": format!("Cannot link task to session '{reference}': linking another session requires agent-run delegation lineage with that session for this task."),
                "error_code": "TASK_CLAIM_CONFLICT",
                "target_session": target.to_string(),
            }))
        }
        Ok(claims::LinkOutcome::ClaimConflict { owner, seq }) => {
            let task_ref = seq.map_or_else(|| task.to_string(), |seq| format!("#{seq}"));
            Ok(json!({
                "success": false,
                "status": "error",
                "error": format!("Cannot link_task_to_session: task {task_ref} is claimed by session '{owner}'."),
                "error_code": "TASK_CLAIM_CONFLICT",
                "claimed_by": owner.to_string(),
                "message": "Message the owner via gobby-agents:send_message; claim_task if the claim is stale.",
            }))
        }
        Err(WriteError::NotFound(_)) => Ok(failure(format!("Task {reference} not found"))),
        Err(WriteError::Invalid(message)) => Ok(failure(message)),
        Err(error) => Err(write_failure(error)),
    }
}
