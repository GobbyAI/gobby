//! The tools that read executions, their history and a session's step status.
//!
//! No reply holds an approval token: steps are built field by field.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::mcp::ToolContext;
use gobby_core::session_variables::SessionVariableError;
use gobby_runtime::pystr;
use gobby_sessions::refs::{SessionReference, resolve_session_ref, resolve_session_ref_in_project};
use gobby_sessions::step_instances::step_policy;
use gobby_sessions::variables::full_layered_variables;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{ExecutionToolPorts, message, project_context};
use crate::executions::{
    ExecutionFilter, ExecutionSearch, ExecutionStatus, ExecutionStore, PipelineExecution,
    StepExecution,
};
use crate::http::iso;

const STATUSES: [ExecutionStatus; 7] = [
    ExecutionStatus::Pending,
    ExecutionStatus::Running,
    ExecutionStatus::WaitingApproval,
    ExecutionStatus::Completed,
    ExecutionStatus::Failed,
    ExecutionStatus::Cancelled,
    ExecutionStatus::Interrupted,
];

const NO_SESSION: &str = "session_id is required: pass it on the outer call_tool call, \
     call_tool(server_name='gobby-workflows', tool_name='get_step_status', \
     session_id='<your Gobby Session ID>'). \
     It is never guessed, so one session cannot read another's variables.";

pub(super) async fn status(store: &ExecutionStore, id: &str) -> Result<Value, String> {
    let failed = |error: DomainError| format!("Failed to get status: {}", error.message());
    let execution =
        Uuid::parse_str(id).map_err(|_| "Failed to get status: invalid execution id".to_owned())?;
    let Some(row) = store.get_execution(execution).await.map_err(failed)? else {
        return Err(format!("Execution '{id}' not found"));
    };
    let steps = store.get_steps_for_execution(execution).await;
    let steps: Vec<_> = steps
        .map_err(failed)?
        .iter()
        .map(|step| {
            json!({
                "id": step.id,
                "step_id": step.step_id,
                "status": step.status.as_str(),
                "started_at": step.started_at.map(iso),
                "completed_at": step.completed_at.map(iso),
                "output": step.output_json,
                "error": step.error,
                "approved_by": step.approved_by,
                "approved_at": step.approved_at.map(iso),
            })
        })
        .collect();
    Ok(json!({
        "success": true,
        "execution": {
            "id": row.id.to_string(),
            "pipeline_name": row.pipeline_name,
            "project_id": row.project_id.to_string(),
            "status": row.status.as_str(),
            "inputs": row.inputs_json,
            "outputs": row.outputs_json,
            "created_at": iso(row.created_at),
            "updated_at": iso(row.updated_at),
            "completed_at": row.completed_at.map(iso),
            "session_id": row.session_id.map(|id| id.to_string()),
            "review": row.review_json,
        },
        "steps": steps,
    }))
}

fn brief(row: &PipelineExecution) -> Value {
    json!({
        "id": row.id.to_string(),
        "pipeline_name": row.pipeline_name,
        "status": row.status.as_str(),
        "created_at": iso(row.created_at),
        "has_review": row.review_json.is_some(),
    })
}

fn summary(row: &PipelineExecution) -> Value {
    json!({
        "id": row.id.to_string(),
        "pipeline_name": row.pipeline_name,
        "project_id": row.project_id.to_string(),
        "status": row.status.as_str(),
        "session_id": row.session_id.map(|id| id.to_string()),
        "parent_execution_id": row.parent_execution_id.map(|id| id.to_string()),
        "created_at": iso(row.created_at),
        "updated_at": iso(row.updated_at),
        "completed_at": row.completed_at.map(iso),
        "has_review": row.review_json.is_some(),
    })
}

fn step_summary(step: &StepExecution) -> Value {
    let mut summary = json!({"step_id": step.step_id, "status": step.status.as_str()});
    if let Some(error) = step.error.as_deref().filter(|error| !error.is_empty()) {
        summary["error_present"] = json!(true);
        summary["error_chars"] = json!(error.chars().count());
    }
    summary
}

/// The page's entries, each with its steps when `include_steps` is set.
async fn entries(
    store: &ExecutionStore,
    rows: &[PipelineExecution],
    format: fn(&PipelineExecution) -> Value,
    include_steps: bool,
) -> Result<Vec<Value>, String> {
    let mut entries: Vec<_> = rows.iter().map(format).collect();
    if include_steps {
        let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
        // One group per execution, in the order of `ids`.
        let steps = store.get_steps_for_executions(&ids).await;
        for (entry, (_, steps)) in entries.iter_mut().zip(steps.map_err(message)?) {
            entry["steps"] = steps.iter().map(step_summary).collect();
        }
    }
    Ok(entries)
}

fn status_filter(args: &Value) -> Result<Option<ExecutionStatus>, String> {
    let Some(text) = args["status"].as_str() else {
        return Ok(None);
    };
    let found = STATUSES.into_iter().find(|status| status.as_str() == text);
    found.map(Some).ok_or_else(|| {
        let valid = STATUSES.map(|status| pystr::repr(status.as_str()));
        format!("Invalid status '{text}'. Valid: [{}]", valid.join(", "))
    })
}

/// The registry admits whole numbers only, but one past 64 bits passes there.
fn integer(args: &Value, field: &str, default: i64) -> Result<i64, String> {
    match &args[field] {
        Value::Null => Ok(default),
        value => value
            .as_i64()
            .or_else(|| {
                let whole = value.as_f64()?;
                (whole.abs() < 2f64.powi(53)).then_some(whole as i64)
            })
            .ok_or_else(|| format!("Invalid pagination: {field} is out of range")),
    }
}

fn id_filter(args: &Value, field: &str) -> Result<Option<Uuid>, String> {
    args[field]
        .as_str()
        .map(|id| Uuid::parse_str(id).map_err(|_| format!("Invalid {field}")))
        .transpose()
}

fn page_error(error: DomainError) -> String {
    if error.class() == DomainErrorClass::Validation {
        return format!("Invalid pagination: {}", error.message());
    }
    message(error)
}

pub(super) async fn list(store: &ExecutionStore, args: &Value) -> Result<Value, String> {
    let status = status_filter(args)?;
    let (limit, offset) = (integer(args, "limit", 50)?, integer(args, "offset", 0)?);
    let filter = ExecutionFilter {
        pipeline_name: args["pipeline_name"].as_str(),
        session_id: id_filter(args, "session_id")?,
        parent_execution_id: id_filter(args, "parent_execution_id")?,
    };
    let rows = store.list_executions(status, filter, limit, offset).await;
    let rows = rows.map_err(page_error)?;
    let total = store.count_executions(status, filter).await;
    let total = total.map_err(message)?;
    let counts = store.status_summary_for_executions(filter).await;
    let format = if args["brief"] == false {
        summary
    } else {
        brief
    };
    Ok(json!({
        "success": true,
        "executions": entries(store, &rows, format, args["include_steps"] == true).await?,
        "total": total,
        "limit": limit,
        "offset": offset,
        "status_summary": counts.map_err(message)?,
    }))
}

pub(super) async fn search(store: &ExecutionStore, args: &Value) -> Result<Value, String> {
    let query = pystr::strip(args["query"].as_str().unwrap_or_default());
    if query.is_empty() {
        return Err("Query must not be empty".to_owned());
    }
    let search = ExecutionSearch {
        query,
        search_errors: args["search_errors"] != false,
        search_outputs: args["search_outputs"] == true,
        status: status_filter(args)?,
    };
    let (limit, offset) = (integer(args, "limit", 20)?, integer(args, "offset", 0)?);
    let rows = store.search_executions(search, limit, offset).await;
    let rows = rows.map_err(page_error)?;
    let total = store.count_search_executions(search).await;
    Ok(json!({
        "success": true,
        "executions": entries(store, &rows, summary, args["include_steps"] == true).await?,
        "total": total.map_err(message)?,
        "limit": limit,
        "offset": offset,
        "query": query,
    }))
}

pub(super) async fn clear_history(
    store: &ExecutionStore,
    pipeline_name: &str,
    confirm: bool,
) -> Result<Value, String> {
    let history = if confirm {
        store.clear_pipeline_execution_history(pipeline_name).await
    } else {
        store
            .preview_pipeline_execution_history(pipeline_name)
            .await
    }
    .map_err(message)?;
    let refused = confirm && history.status.as_str() == "blocked";
    let blockers: Vec<_> = history
        .blockers
        .iter()
        .map(|run| {
            json!({
                "id": run.id.to_string(),
                "pipeline_name": run.pipeline_name,
                "status": run.status,
            })
        })
        .collect();
    let mut reply = json!({
        "success": !refused,
        "confirmed": confirm,
        "pipeline_name": history.pipeline_name,
        "project_id": history.project_id.to_string(),
        "matching_count": history.matching_count,
        "terminal_count": history.terminal_count,
        "selected_count": history.selected_count,
        "descendant_count": history.descendant_count,
        "status_counts": history.status_counts,
        "selected_status_counts": history.selected_status_counts,
        "blocking_count": history.blocking_count,
        "blockers": blockers,
        "can_clear": history.can_clear,
        "status": history.status.as_str(),
        "deleted_count": history.deleted_count,
        "deleted_descendant_count": history.deleted_descendant_count,
    });
    if refused {
        reply["error"] = json!(
            "Refusing to clear pipeline history while selected executions or descendants are active"
        );
    }
    Ok(reply)
}

fn no_step_status(error: &str) -> Value {
    json!({"success": false, "has_workflow": false, "error": error})
}

/// Another session is read only in the caller's project. Any other one answers like a session
/// that does not exist, which differs from Python on purpose.
pub(super) async fn step_status(
    ports: &ExecutionToolPorts,
    context: &ToolContext,
    asked: Option<&str>,
) -> Result<Value, String> {
    let own = context.session_id.as_deref().filter(|id| !id.is_empty());
    let Some(reference) = asked.filter(|id| !id.is_empty()).or(own) else {
        return Ok(no_step_status(NO_SESSION));
    };
    let project = project_context(context)?;
    let read = ports
        .pool
        .read_snapshot(async |tx| {
            let found = if Some(reference) == own {
                resolve_session_ref(tx, reference, project).await?
            } else if let Some(project) = project {
                resolve_session_ref_in_project(tx, reference, project).await?
            } else {
                SessionReference::NotFound
            };
            let session = match found.or_python_error(reference, project) {
                Ok(session) => session,
                Err(error) => return Ok(no_step_status(&error)),
            };
            let variables = full_layered_variables(tx, session).await?;
            let mut reply = json!({
                "success": true,
                "has_workflow": false,
                "session_id": session.to_string(),
            });
            // Python also shows an instance that is no longer enabled.
            if let Some(policy) = step_policy(tx, session, true).await?
                && let Some((snapshot, installed)) = policy.validated_workflows(session)
            {
                let mut own = Map::new();
                if let Some(defaults) = installed.as_ref().and_then(|w| w["variables"].as_object())
                {
                    own.extend(defaults.clone());
                }
                own.extend(policy.variables);
                let workflow = installed.unwrap_or(snapshot);
                let steps = workflow["steps"].as_array().into_iter().flatten();
                reply["has_workflow"] = json!(true);
                reply["agent_name"] = json!(policy.agent_name);
                reply["current_step"] = json!(policy.current_step);
                reply["steps"] = steps.map(|step| step["name"].clone()).collect();
                reply["exit_condition"] = workflow["exit_condition"].clone();
                reply["variables"] = Value::Object(own);
            }
            reply["session_variables"] = Value::Object(variables);
            Ok::<_, SessionVariableError>(reply)
        })
        .await;
    read.map_err(|error| message(DomainError::internal(error)))
}
