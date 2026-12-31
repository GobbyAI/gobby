//! Dormant expansion run reads, validation and QA on the Tasks operations server.

use std::sync::Arc;

use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_plans::expansion::{validate_applied_run, validate_compiled_spec};
use gobby_plans::expansion_runs::{self, ExpansionRun};
use serde_json::{Value, json};
use uuid::Uuid;

use super::update::caller;
use super::{Arguments, pool_failure, raised, read_tool, recorded, scope, tool};

const RUN_SCHEMA: &str = r#"{"type":"object","properties":{"run_id":{"type":"string","description":"Expansion run ID"}},"required":["run_id"]}"#;
const LATEST_SCHEMA: &str = r#"{"type":"object","properties":{"task_id":{"type":"string","description":"Task reference"},"project":{"type":"string","description":"Optional project ref for task resolution","default":null}},"required":["task_id"]}"#;
const SAVE_QA_SCHEMA: &str = r#"{"type":"object","properties":{"run_id":{"type":"string","description":"Expansion run ID"},"qa_result":{"type":"object","description":"QA findings to store on the expansion run"}},"required":["run_id","qa_result"]}"#;

recorded!(GetExpansionRun, RUN_SCHEMA);
recorded!(GetLatestExpansionRun, LATEST_SCHEMA);
recorded!(SaveExpansionQaResult, SAVE_QA_SCHEMA);
recorded!(CheckExpansionQaResult, RUN_SCHEMA);
recorded!(ValidateExpansionRun, RUN_SCHEMA);

pub(super) fn tools(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![
        read_tool::<GetExpansionRun, _, _>(
            pool,
            "get_expansion_run",
            "Get the current status and stored data for an expansion run.",
            "Get the current status and stored data for an expansion run. Requires: run_id",
            |pool, _, args| async move {
                let run_id = args.str("run_id").unwrap_or_default();
                Ok(run_answer(run_id, get_run(&pool, run_id).await?))
            },
        ),
        read_tool::<GetLatestExpansionRun, _, _>(
            pool,
            "get_latest_expansion_run",
            "Get the most recent expansion run for a task.",
            "Get the most recent expansion run for a task. Requires: task_id",
            latest,
        ),
        tool::<SaveExpansionQaResult, _, _>(
            pool,
            "save_expansion_qa_result",
            "Persist QA findings on an expansion run.",
            "Persist QA findings on an expansion run. Requires: run_id, qa_result",
            |pool, context, args| async move {
                require_expansion_writer(&pool, &context, "save_expansion_qa_result").await?;
                let run_id = args.str("run_id").unwrap_or_default();
                let id = parse_run_id(run_id)?;
                let qa = args
                    .value("qa_result")
                    .ok_or_else(|| raised("QA result is required"))?;
                let run = expansion_runs::save_qa_result(&pool, id, qa)
                    .await
                    .map_err(transaction_failure)?;
                Ok(run_answer(run_id, run))
            },
        ),
        read_tool::<CheckExpansionQaResult, _, _>(
            pool,
            "check_expansion_qa_result",
            "Read QA findings stored on an expansion run.",
            "Read QA findings stored on an expansion run. Requires: run_id",
            |pool, _, args| async move {
                let run_id = args.str("run_id").unwrap_or_default();
                let Some(run) = get_run(&pool, run_id).await? else {
                    return Ok(missing_run(run_id));
                };
                Ok(check_answer(run_id, run.qa_result))
            },
        ),
        read_tool::<ValidateExpansionRun, _, _>(
            pool,
            "validate_expansion_run",
            "Validate a compiled or applied expansion run.",
            "Validate a compiled or applied expansion run. Requires: run_id",
            |pool, _, args| async move {
                validate_run(&pool, args.str("run_id").unwrap_or_default()).await
            },
        ),
    ]
}

pub(super) async fn require_expansion_writer(
    pool: &Pool,
    context: &ToolContext,
    tool: &str,
) -> Result<(), ToolError> {
    if let Some(ToolCaller::DaemonOwned { launcher }) = &context.caller
        && (launcher.run_fact().is_some()
            || matches!(
                launcher,
                LauncherScope::Bound {
                    user_id: Some(_),
                    ..
                }
            ))
    {
        return Ok(());
    }
    caller(pool, context, tool).await.map(|_| ())
}

pub(super) fn transaction_failure(error: TransactionError) -> ToolError {
    match error {
        TransactionError::Pool(error) => pool_failure(error),
        other => raised(other),
    }
}

pub(super) fn parse_run_id(run_id: &str) -> Result<Uuid, ToolError> {
    Uuid::parse_str(run_id)
        .map_err(|_| raised(format!("invalid input syntax for type uuid: {run_id:?}")))
}

pub(super) async fn get_run(pool: &Pool, run_id: &str) -> Result<Option<ExpansionRun>, ToolError> {
    let id = parse_run_id(run_id)?;
    pool.transaction(None, async |tx| expansion_runs::get(tx, id).await)
        .await
        .map_err(transaction_failure)
}

async fn validate_run(pool: &Pool, run_id: &str) -> Result<Value, ToolError> {
    let id = parse_run_id(run_id)?;
    pool.transaction(None, async |tx| {
        let Some(run) = expansion_runs::get(tx, id).await? else {
            return Ok(missing_run(run_id));
        };
        let Some(compiled_spec) = run.compiled_spec else {
            return Ok(json!({"error": format!("Expansion run {run_id} has no compiled spec")}));
        };
        let compiled = validate_compiled_spec(&compiled_spec);
        let applied = match run.task_id_map.as_ref() {
            Some(mapping) if expansion_runs::json_truthy(mapping) => match mapping.as_object() {
                Some(mapping) => {
                    validate_applied_run(tx, run.project_id, &compiled_spec, mapping).await?
                }
                None => {
                    json!({"valid": false, "errors": ["Applied task mapping must be an object"]})
                }
            },
            _ => Value::Null,
        };
        Ok(json!({"success": true, "run_id": run_id, "compiled": compiled, "applied": applied}))
    })
    .await
    .map_err(transaction_failure)
}

async fn latest(
    pool: Arc<Pool>,
    context: ToolContext,
    arguments: Arguments<GetLatestExpansionRun>,
) -> Result<Value, ToolError> {
    let client = pool.get().await.map_err(pool_failure)?;
    let project = match scope::project_filter(&client, &context, &arguments).await? {
        Ok(project) => project,
        Err(error) => return Ok(json!({"error": error})),
    };
    let task = arguments.str("task_id").unwrap_or_default();
    let task_id = match scope::task_id(&client, &context, task, project.as_deref()).await? {
        Ok(id) => Uuid::parse_str(&id).map_err(raised)?,
        Err(error) => return Ok(json!({"error": format!("Task not found: {error}")})),
    };
    drop(client);
    let run = pool
        .transaction(None, async |tx| {
            expansion_runs::get_latest_for_task(tx, task_id).await
        })
        .await
        .map_err(transaction_failure)?;
    Ok(json!({"run": run.map(|run| run.summarize())}))
}

pub(super) fn missing_run(run_id: &str) -> Value {
    json!({"error": format!("Expansion run {run_id} not found")})
}

fn run_answer(run_id: &str, run: Option<ExpansionRun>) -> Value {
    match run {
        Some(run) => json!({"run": run.summarize()}),
        None => missing_run(run_id),
    }
}

fn check_answer(run_id: &str, qa_result: Option<Value>) -> Value {
    let Some(qa_result) = qa_result else {
        return json!({
            "run_id": run_id,
            "qa_status": "skipped",
            "reason": "No QA result stored on expansion run",
        });
    };
    let passed = qa_result
        .get("passed")
        .is_some_and(expansion_runs::json_truthy);
    json!({
        "run_id": run_id,
        "qa_status": if passed { "passed" } else { "failed" },
        "qa_result": qa_result,
    })
}
