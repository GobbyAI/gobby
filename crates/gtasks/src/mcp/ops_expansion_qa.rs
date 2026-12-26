//! The dormant `run_expansion_qa_coverage` (`_expansion_registry.py:680`).

use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolError};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use super::{Arguments, recorded, tool};

const SCHEMA: &str = r#"{"type":"object","properties":{"run_id":{"type":"string","description":"Expansion run ID"},"plan_path":{"type":["string","null"],"description":"Plan file path; derived from the run when omitted","default":null},"plan_id":{"type":["string","null"],"description":"Stable plan identifier; derived from the run when omitted","default":null},"plan_hash":{"type":["string","null"],"description":"Expected SHA-256 plan hash; derived from the run when omitted","default":null},"root_task":{"type":["string","null"],"description":"Root task ref; derived from the run when omitted","default":null},"project_id":{"type":["string","null"],"description":"Project UUID; derived from the run when omitted","default":null},"task_tree":{"type":"string","description":"Coverage task tree source; only db is supported here","enum":["db"],"default":"db"},"regenerate":{"type":"boolean","description":"Allow same-identity manifest regeneration","default":false}},"required":["run_id"]}"#;

recorded!(RunExpansionQaCoverage, SCHEMA);

pub(super) fn tools(pool: &Arc<Pool>) -> Vec<ToolDefinition> {
    vec![tool::<RunExpansionQaCoverage, _, _>(
        pool,
        "run_expansion_qa_coverage",
        "Run plan coverage for expansion QA with task-tree=db, persist the manifest, \
         store task artifact pointers, and return the mechanical review action.",
        "Run plan coverage for expansion QA with task-tree=db, persist the manifest, \
         store task artifact poin",
        |pool, context, arguments| async move { run(&pool, &context, &arguments).await },
    )]
}

#[cfg(unix)]
async fn run(
    pool: &Pool,
    context: &ToolContext,
    arguments: &Arguments<RunExpansionQaCoverage>,
) -> Result<Value, ToolError> {
    use super::ops_expansion::parse_run_id;
    use gobby_core::mcp::ToolCaller;

    use super::{scope, write_failure};
    use crate::write::WriteError;
    use crate::write::expansion::{QaRequest, qa_coverage};

    let tree = arguments.str("task_tree").unwrap_or("db");
    if tree != "db" {
        return Ok(json!({"ok": false, "error": "unsupported_task_tree", "task_tree": tree}));
    }
    // Only a daemon-owned call may name no project; the run's own project counts there.
    let caller_project = match &context.caller {
        Some(ToolCaller::Session { project_id, .. } | ToolCaller::Agent { project_id, .. }) => {
            Some(project_id.as_str())
        }
        Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. }) => {
            scope::context_project(context)
        }
        Some(ToolCaller::DaemonOwned { .. }) | None => None,
    };
    if caller_project.is_none() && !matches!(context.caller, Some(ToolCaller::DaemonOwned { .. })) {
        return Ok(json!({"ok": false, "error": "no verified caller project for expansion QA"}));
    }
    let run_id = arguments.str("run_id").unwrap_or_default();
    let request = QaRequest {
        run_id: parse_run_id(run_id)?,
        plan_path: arguments.str("plan_path"),
        plan_id: arguments.str("plan_id"),
        plan_hash: arguments.str("plan_hash"),
        root_task: arguments.str("root_task"),
        project_id: arguments.str("project_id"),
        regenerate: arguments.bool("regenerate").unwrap_or(false),
        caller_project,
        machine: context.machine_id.as_deref(),
    };
    match qa_coverage(pool, &request).await {
        Ok(Some(answer)) => Ok(answer),
        Ok(None) => Ok(json!({
            "ok": false, "error": format!("Expansion run {run_id} not found"),
        })),
        Err(error @ WriteError::Invalid(_)) => Ok(json!({"ok": false, "error": error.to_string()})),
        Err(WriteError::Checkout(refusal)) => {
            let mut answer = refusal.answer();
            answer["ok"] = json!(false);
            Ok(answer)
        }
        Err(error) => Err(write_failure(error)),
    }
}

/// Outside Unix the plan folder has no guarded reader, so nothing is read or written.
#[cfg(not(unix))]
async fn run(
    _pool: &Pool,
    _context: &ToolContext,
    _arguments: &Arguments<RunExpansionQaCoverage>,
) -> Result<Value, ToolError> {
    Ok(json!({
        "ok": false,
        "error": "expansion QA coverage requires a Unix checkout reader; the plan was not read",
        "error_type": "platform_unsupported",
    }))
}
