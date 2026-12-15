//! The composed rule pass answers the session and task helpers of a step handler's `when` from
//! the hub. Python evaluates the handler's `when` with helpers built over its session and task
//! managers (enforcement_handlers.py `_process_step_before_mcp_tool`; safe_evaluator.py:579,
//! :612).

use std::sync::Arc;

use anyhow::Result;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::front_door::hook_runtime::policy::rule_pass;
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PolicyOutcome};
use serde_json::{Map, Value, json};

use super::{GATEWAY_TOOL, MCP_SERVER, seams};
use crate::hook_execution::{EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

const STOPPED: &str = "a synthetic stop holds the call";
const UNCOMMITTED: &str = "a synthetic task holds the call";

/// A step's before-call blocks on a session helper and on a task helper. Neither holds, so the
/// call is allowed: a helper with no reader would refuse it. Once the session has a pending stop
/// signal, the session helper's block refuses the call.
#[test]
fn step_handler_reads_session_and_task_helpers() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let snapshot = json!({"steps": [{"name": "work", "on_mcp_before": [
        {"server": MCP_SERVER, "tool": GATEWAY_TOOL, "action": "block", "reason": STOPPED,
         "when": "has_stop_signal(session_id)"},
        {"server": MCP_SERVER, "tool": GATEWAY_TOOL, "action": "block", "reason": UNCOMMITTED,
         "when": "task_has_no_commits('#999999')"},
    ]}]});
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO agent_step_instances (id, session_id, agent_name, current_step, snapshot_json)
         VALUES (gen_random_uuid(), $1::text::uuid, 'fixture-seat', 'work', $2::text::jsonb)",
        &[&SESSION, &snapshot.to_string()],
    )?;
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let call = CanonicalCall {
        server: MCP_SERVER.to_owned(),
        tool: GATEWAY_TOOL.to_owned(),
        arguments: Map::new(),
    };
    let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));

    let decided = runtime.block_on(passes.gateway.before(&caller, &call));
    assert!(
        matches!(decided, Ok(PolicyOutcome::Allow)),
        "neither helper holds, so the call is allowed: {decided:?}"
    );

    admin.execute(
        "INSERT INTO session_stop_signals (session_id, source, requested_at)
         VALUES ($1::text::uuid, 'fixture', now())",
        &[&SESSION],
    )?;
    let decided = runtime.block_on(passes.gateway.before(&caller, &call));
    let error = match &decided {
        Ok(PolicyOutcome::Deny(payload)) => payload["error"].clone(),
        _ => Value::Null,
    };
    assert!(
        error.as_str().is_some_and(|error| error.contains(STOPPED)),
        "the pending stop signal's block refuses the call: {decided:?}"
    );
    Ok(())
}
