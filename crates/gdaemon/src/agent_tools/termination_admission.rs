//! Public arguments and trusted dispatch facts for the termination tools.

use gobby_agents::runs::AgentRunRow;
use gobby_agents::stale_helpers::check_helpers;
use gobby_agents::termination_requests::{AdmittedKill, KillRequest, check_kill, check_stop};
use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::Pool;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::attachment_facts::{MailboxFacts, resolve_session};

#[derive(Deserialize, JsonSchema)]
pub(super) struct StopArgs {
    pub run_id: String,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct KillArgs {
    run_id: Option<String>,
    session_id: Option<String>,
    #[serde(default = "term")]
    signal: String,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    pub debug: bool,
    #[serde(default = "default_stop")]
    pub stop: bool,
    status: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub(super) struct HelperArgs {
    parent_session_id: String,
    agent_name: String,
}

fn term() -> String {
    "TERM".to_owned()
}

const fn default_stop() -> bool {
    true
}

/// ToolContext is the gateway's verified dispatch context, never a tool argument.
pub(super) fn caller(context: &ToolContext) -> Option<Uuid> {
    context.session_id.as_deref()?.parse().ok()
}

fn project(context: &ToolContext) -> Option<Uuid> {
    context.project_id.as_deref()?.parse().ok()
}

pub(super) async fn stop(
    pool: &Pool,
    definitions: &MailboxFacts,
    context: &ToolContext,
    run_id: &str,
) -> Result<AgentRunRow, Value> {
    let run = check_stop(pool, definitions, caller(context), run_id)
        .await
        .map_err(|_| lookup_failed())??
        .ok_or_else(|| failure(format!("Agent run {run_id} not found")))?;

    use gobby_agents::runs::RunStatus;
    let status = match run.status {
        RunStatus::Pending | RunStatus::Running => return Ok(run),
        RunStatus::Queued => "queued",
        RunStatus::Success => "success",
        RunStatus::Error => "error",
        RunStatus::Timeout => "timeout",
        RunStatus::Cancelled => "cancelled",
    };
    Err(failure(format!("Cannot stop agent in status: {status}")))
}

pub(super) async fn kill(
    pool: &Pool,
    definitions: &MailboxFacts,
    context: &ToolContext,
    args: &KillArgs,
) -> Result<AdmittedKill, Value> {
    check_kill(
        pool,
        definitions,
        caller(context),
        project(context),
        KillRequest {
            run_id: args.run_id.as_deref(),
            session_id: args.session_id.as_deref(),
            signal: &args.signal,
            force: args.force,
            status: args.status.as_deref(),
        },
    )
    .await
    .map_err(|_| lookup_failed())?
}

pub(super) async fn helpers(
    pool: &Pool,
    definitions: &MailboxFacts,
    context: &ToolContext,
    args: &HelperArgs,
) -> Result<Vec<Uuid>, Value> {
    if args.parent_session_id.is_empty() {
        return Err(failure("parent_session_id is required"));
    }
    if args.agent_name.is_empty() {
        return Err(failure("agent_name is required"));
    }
    let client = pool.get().await.map_err(|_| lookup_failed())?;
    let parent = resolve_session(&client, &args.parent_session_id, project(context))
        .await
        .map_err(|error| failure(error.to_string()))?;
    drop(client);
    check_helpers(pool, definitions, caller(context), parent, &args.agent_name)
        .await
        .map_err(|_| lookup_failed())?
}

fn lookup_failed() -> Value {
    failure("Agent run lookup failed")
}

fn failure(error: impl Into<Value>) -> Value {
    json!({"success": false, "error": error.into()})
}
