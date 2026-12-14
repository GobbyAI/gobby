//! The `gobby-tasks-ops` and `gobby-hub` reads (`tasks/_affected_files.py:250-309`,
//! `tasks/_artifacts.py:293-299`, `hub.py:159-231`).

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use super::descriptors::*;
use super::{Arguments, pool_failure, raised, read_tool, recorded, scope};
use crate::{files, hub};

recorded!(GetAffectedFiles, GET_AFFECTED_FILES_SCHEMA);
recorded!(FindFileOverlaps, FIND_FILE_OVERLAPS_SCHEMA);
recorded!(GetArtifacts, GET_ARTIFACTS_SCHEMA);
recorded!(ListCrossProjectTasks, LIST_CROSS_PROJECT_TASKS_SCHEMA);

pub(super) fn affected_files(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![
        read_tool::<GetAffectedFiles, _, _>(
            pool,
            "get_affected_files",
            GET_AFFECTED_FILES_DESCRIPTION,
            GET_AFFECTED_FILES_BRIEF,
            get_affected_files,
        ),
        read_tool::<FindFileOverlaps, _, _>(
            pool,
            "find_file_overlaps",
            FIND_FILE_OVERLAPS_DESCRIPTION,
            FIND_FILE_OVERLAPS_BRIEF,
            find_file_overlaps,
        ),
    ]
}

pub(super) fn artifacts(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![read_tool::<GetArtifacts, _, _>(
        pool,
        "get_artifacts",
        GET_ARTIFACTS_DESCRIPTION,
        GET_ARTIFACTS_BRIEF,
        get_artifacts,
    )]
}

pub(super) fn hub(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![read_tool::<ListCrossProjectTasks, _, _>(
        pool,
        "list_cross_project_tasks",
        LIST_CROSS_PROJECT_TASKS_DESCRIPTION,
        LIST_CROSS_PROJECT_TASKS_BRIEF,
        list_cross_project_tasks,
    )]
}

async fn get_affected_files(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<GetAffectedFiles>,
) -> Result<Value, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let reference = arguments.str("task_id").unwrap_or_default();
    match scope::task_id(&client, &context, reference, None).await? {
        Ok(id) => files::get_affected_files(&client, &id)
            .await
            .map_err(raised),
        Err(error) => Ok(json!({"error": format!("Invalid task_id: {error}")})),
    }
}

async fn find_file_overlaps(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<FindFileOverlaps>,
) -> Result<Value, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let mut ids = Vec::new();
    for reference in arguments.strings("task_ids").unwrap_or_default() {
        match scope::task_id(&client, &context, reference, None).await? {
            Ok(id) => ids.push(id),
            Err(error) => {
                return Ok(json!({"error": format!("Invalid task_id '{reference}': {error}")}));
            }
        }
    }
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    files::find_file_overlaps(&client, &ids)
        .await
        .map_err(raised)
}

async fn get_artifacts(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<GetArtifacts>,
) -> Result<Value, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let reference = arguments.str("task_id").unwrap_or_default();
    match scope::task_id(&client, &context, reference, None).await? {
        Ok(id) => files::get_artifacts(&client, &id).await.map_err(raised),
        Err(error) => Ok(json!({"error": format!("Invalid task_id: {error}")})),
    }
}

/// Every project's tasks, whoever calls: the hub-wide operator view Python gives.
async fn list_cross_project_tasks(
    pool: Arc<Pool>,
    _context: ToolContext,
    arguments: Arguments<ListCrossProjectTasks>,
) -> Result<Value, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let limit = arguments.int("limit").unwrap_or(50);
    Ok(hub::list_cross_project_tasks_by_state(&client, arguments.str("state"), limit).await)
}
