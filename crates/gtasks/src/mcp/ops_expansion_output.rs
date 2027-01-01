//! The dormant tools that repair or delete what an expansion run produced:
//! `wire_affected_files_from_run` (`mcp_proxy/tools/tasks/_affected_files.py:331`) and
//! `reset_expansion_output` (`_expansion_registry.py:401`).

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use gobby_plans::expansion_runs::json_truthy;
use serde_json::{Value, json};
use uuid::Uuid;

use super::ops_expansion::{get_run, missing_run, parse_run_id, require_expansion_writer};
use super::update::caller;
use super::{
    Arguments, OPS_DESCRIPTION, OPS_SERVER, pool_failure, raised, recorded, scope, tool,
    write_failure,
};
use crate::close::close_vacated_parent;
use crate::closure::ClosureEvaluator;
use crate::write::WriteError;
use crate::write::crud::WriteWithCloseError;
use crate::write::expansion::{reset_in, wire_files};

const WIRE_SCHEMA: &str = r#"{"type":"object","properties":{"run_id":{"type":"string","description":"Expansion run ID with compiled spec and applied task map"}},"required":["run_id"]}"#;
const RESET_SCHEMA: &str = r#"{"type":"object","properties":{"task_id":{"type":"string","description":"Task reference to reset"},"run_id":{"type":"string","description":"Optional expansion run ID to reset","default":null},"project":{"type":"string","description":"Optional project ref for task resolution","default":null}},"required":["task_id"]}"#;

recorded!(WireAffectedFilesFromRun, WIRE_SCHEMA);
recorded!(ResetExpansionOutput, RESET_SCHEMA);

pub(super) fn wire_tool(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<WireAffectedFilesFromRun, _, _>(
        pool,
        "wire_affected_files_from_run",
        "Re-apply affected files from a compiled expansion run using stable task IDs.",
        "Re-apply affected files from a compiled expansion run using stable task IDs. \
         Requires: run_id",
        |pool, context, arguments| async move { wire(&pool, &context, &arguments).await },
    )]
}

/// The reset tool. `evaluator` closes the parents a reset leaves without children.
pub(super) struct ResetFamily {
    pub pool: Arc<Pool>,
    pub evaluator: Arc<dyn ClosureEvaluator>,
}

impl ToolFamily for ResetFamily {
    fn server(&self) -> ToolServer {
        let evaluator = Arc::clone(&self.evaluator);
        let reset = tool::<ResetExpansionOutput, _, _>(
            &self.pool,
            "reset_expansion_output",
            "Delete generated output for the latest or specified expansion run.",
            "Delete generated output for the latest or specified expansion run. Requires: task_id",
            move |pool, context, arguments| {
                let evaluator = Arc::clone(&evaluator);
                async move { reset(&pool, evaluator.as_ref(), &context, &arguments).await }
            },
        );
        ToolServer::new(OPS_SERVER, OPS_DESCRIPTION, vec![reset])
    }
}

fn refused(error: impl std::fmt::Display) -> Value {
    json!({"error": error.to_string()})
}

async fn wire(
    pool: &Pool,
    context: &ToolContext,
    arguments: &Arguments<WireAffectedFilesFromRun>,
) -> Result<Value, ToolError> {
    require_expansion_writer(pool, context, "wire_affected_files_from_run").await?;
    let run_id = arguments.str("run_id").unwrap_or_default();
    let Some(run) = get_run(pool, run_id).await? else {
        return Ok(missing_run(run_id));
    };
    let Some(spec) = run.compiled_spec.filter(json_truthy) else {
        return Ok(refused("Expansion run has no compiled spec"));
    };
    let Some(map) = run.task_id_map.filter(json_truthy) else {
        return Ok(refused("Expansion run has no applied task mapping"));
    };
    let tasks = spec["tasks"].as_array().map_or(&[][..], Vec::as_slice);
    let mut wired = Vec::new();
    for item in tasks {
        let files: Vec<String> = item["affected_files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let created = item["id"]
            .as_str()
            .and_then(|id| map.get(id)?.as_str())
            .filter(|id| !id.is_empty());
        if let Some(created) = created.filter(|_| !files.is_empty()) {
            wired.push((Uuid::parse_str(created).map_err(raised)?, files));
        }
    }
    wire_files(pool, &wired).await.map_err(write_failure)?;
    Ok(json!({
        "run_id": run_id,
        "wired": wired.len(),
        "total_tasks": tasks.len(),
        "skipped": tasks.len() - wired.len(),
    }))
}

async fn reset(
    pool: &Pool,
    evaluator: &dyn ClosureEvaluator,
    context: &ToolContext,
    arguments: &Arguments<ResetExpansionOutput>,
) -> Result<Value, ToolError> {
    if caller(pool, context, "reset_expansion_output")
        .await?
        .is_none()
    {
        return Ok(refused(
            "No session context available. Ensure session_id is set.",
        ));
    }
    let task = {
        let client = pool.get().await.map_err(pool_failure)?;
        let project = match scope::project_filter(&client, context, arguments).await? {
            Ok(project) => project,
            Err(error) => return Ok(refused(error)),
        };
        let reference = arguments.str("task_id").unwrap_or_default();
        match scope::task_id(&client, context, reference, project.as_deref()).await? {
            Ok(id) => Uuid::parse_str(&id).map_err(raised)?,
            Err(error) => return Ok(refused(format!("Task not found: {error}"))),
        }
    };
    let run = arguments
        .str("run_id")
        .filter(|run| !run.is_empty())
        .map(parse_run_id)
        .transpose()?;
    let (output, vacated) = match reset_in(pool, task, run).await {
        Ok(reset) => reset,
        Err(error @ WriteError::Invalid(_)) => return Ok(refused(error)),
        Err(error) => return Err(write_failure(error)),
    };
    // Python's delete closes a parent that lost its last child.
    for parent in vacated {
        close_vacated_parent(pool, &parent, evaluator)
            .await
            .map_err(|error| raised(WriteWithCloseError::AfterCommit(error)))?;
    }
    Ok(json!({"success": true, "reset": {
        "parent_task_id": output.parent_task_id,
        "run_id": output.run_id,
        "deleted_task_ids": output.deleted_task_ids,
    }}))
}
