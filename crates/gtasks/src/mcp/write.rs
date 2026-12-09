//! The `gobby-tasks` writes (`tasks/_crud.py:334`, `tasks/_lifecycle_delete.py:69`,
//! `task_dependencies.py:61-132`).
//!
//! The two dependency tools check no caller in Python, so they run natively. `create_task` and
//! `delete_task` act for the calling session (its project, claim and authority checks), and
//! no native source of caller provenance has landed yet: each refuses the whole call and
//! names that wait rather than run a subset of Python's checks.
//!
//! The four operator extensions on `gobby-tasks-ops` (doctor, stats, validation history,
//! restore) have no Python MCP equivalent and are composed by no production listing.

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use super::descriptors::*;
use super::{Arguments, raised, recorded, scope, tool};
use crate::write::WriteError;
use crate::write::dependencies::{self, DependencyType};

recorded!(CreateTask, CREATE_TASK_SCHEMA);
recorded!(DeleteTask, DELETE_TASK_SCHEMA);
recorded!(AddDependency, ADD_DEPENDENCY_SCHEMA);
recorded!(RemoveDependency, REMOVE_DEPENDENCY_SCHEMA);
recorded!(DoctorTasks, DOCTOR_TASKS_SCHEMA);
recorded!(GetTaskStats, GET_TASK_STATS_SCHEMA);
recorded!(GetValidationHistory, GET_VALIDATION_HISTORY_SCHEMA);
recorded!(RestoreTasks, RESTORE_TASKS_SCHEMA);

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
        |_, _, _| async { operator_stub("doctor_tasks") },
    )]
}

/// `get_task_stats`, an operator extension on `gobby-tasks-ops`.
pub(super) fn stats(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<GetTaskStats, _, _>(
        pool,
        "get_task_stats",
        GET_TASK_STATS_DESCRIPTION,
        GET_TASK_STATS_BRIEF,
        |_, _, _| async { operator_stub("get_task_stats") },
    )]
}

/// `get_validation_history`, an operator extension on `gobby-tasks-ops`.
pub(super) fn validation_history(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<GetValidationHistory, _, _>(
        pool,
        "get_validation_history",
        GET_VALIDATION_HISTORY_DESCRIPTION,
        GET_VALIDATION_HISTORY_BRIEF,
        |_, _, _| async { operator_stub("get_validation_history") },
    )]
}

/// `restore_tasks`, an operator extension on `gobby-tasks-ops`.
pub(super) fn restore(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<RestoreTasks, _, _>(
        pool,
        "restore_tasks",
        RESTORE_TASKS_DESCRIPTION,
        RESTORE_TASKS_BRIEF,
        |_, _, _| async { operator_stub("restore_tasks") },
    )]
}

fn operator_stub(name: &'static str) -> Result<Value, ToolError> {
    Err(raised(WriteError::NotImplemented(name)))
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
    let client = pool.get().await.map_err(raised)?;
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
        Err(error) => Err(raised(error)),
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
        .map_err(raised)?;
    Ok(json!({"removed": true, "task_id": task_id, "depends_on": depends_on}))
}
