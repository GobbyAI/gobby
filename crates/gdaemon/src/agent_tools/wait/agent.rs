use std::collections::HashSet;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use gobby_agents::completion_wait::DurableCompletion;
use gobby_agents::run_outcome::{get_run_outcome_in, get_run_progress_in};
use gobby_agents::runs::{AgentRunRow, RunReadError, RunStatus};
use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_sessions::handoff_stage::headless_provider;
use serde_json::{Value, json};
use uuid::Uuid;

use super::scope::{Lookup, WaitCaller};
use super::{ambiguous, missing, terminal};

const UNAVAILABLE: &str = "Agent completion notification services are unavailable";

pub(super) async fn wait(pool: &Pool, context: &ToolContext, reference: &str) -> Value {
    let Some(caller) = WaitCaller::verified(context) else {
        return failure(
            "missing_session_context",
            "wait_for_agent requires an active MCP session",
        );
    };
    match headless_provider(pool, caller.session_id).await {
        Ok(Some(provider)) => return headless(&provider),
        Ok(None) => {}
        Err(_) => return failure("completion_services_unavailable", UNAVAILABLE),
    }
    let answer = pool
        .transaction(None, async |tx| subscribe(tx, &caller, reference).await)
        .await;
    answer.unwrap_or_else(|_| {
        failure(
            "subscription_persistence_failed",
            "Failed to persist agent completion subscription",
        )
    })
}

async fn subscribe(
    tx: &Transaction<'_>,
    caller: &WaitCaller,
    reference: &str,
) -> Result<Value, RunReadError> {
    let requested = match caller.lookup(tx, reference).await? {
        Lookup::Found(id) => id,
        Lookup::Missing => return Ok(missing(reference)),
        Lookup::Ambiguous(ids) => return Ok(ambiguous(reference, &ids)),
    };
    let mut id = requested;
    let mut visited = HashSet::new();
    let run = loop {
        let Some(run) = caller.run(tx, id, true).await? else {
            return Ok(missing(reference));
        };
        let Some(successor) = successor(&run) else {
            break run;
        };
        if !visited.insert(id) || visited.len() >= 64 {
            return Ok(failure(
                "daemon_resume_chain_corrupt",
                "Invalid agent restart chain",
            ));
        }
        let Ok(next) = Uuid::parse_str(successor) else {
            return Ok(failure(
                "daemon_resume_chain_corrupt",
                "Invalid agent restart successor",
            ));
        };
        id = next;
    };
    // The scoped walk already reached the last row and locked it. The durable
    // outcome read therefore stays on that row, including parked recovery state.
    let outcome = get_run_outcome_in(tx, run.id).await?;
    let (completed, settled) = match outcome {
        DurableCompletion::Settled(result) => (true, Some(result)),
        DurableCompletion::Pending => (false, None),
        DurableCompletion::Missing => return Ok(missing(reference)),
    };
    let mut progress = get_run_progress_in(tx, run.id).await?;
    progress.extend(payload(&run, settled.as_ref()));
    let mut response = Value::Object(progress);
    response["success"] = json!(true);
    response["completed"] = json!(completed);
    response["notification_registered"] = json!(!completed);
    if !completed {
        tx.execute(
            "INSERT INTO completion_subscribers (completion_id, session_id) VALUES ($1, $2)
             ON CONFLICT (completion_id, session_id) DO NOTHING",
            &[&run.id, &caller.session_id],
        )
        .await?;
        response["notification_session_id"] = json!(caller.session_id);
        if run.id != requested || terminal(run.status) {
            response["recovery_pending"] = json!(terminal(run.status));
        }
    }
    Ok(response)
}

fn successor(run: &AgentRunRow) -> Option<&str> {
    run.resume_metadata_json
        .as_ref()?
        .get("daemon_stop_resume_consumed_by_run_id")?
        .as_str()
        .filter(|value| !value.is_empty())
}

fn payload(run: &AgentRunRow, outcome: Option<&Value>) -> serde_json::Map<String, Value> {
    let result = outcome
        .and_then(|value| value.get("result"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(run.result.as_deref());
    let status = if run.status == RunStatus::Success {
        outcome
            .and_then(|value| value.get("status"))
            .and_then(Value::as_str)
            .unwrap_or(run.status.as_str())
    } else {
        run.status.as_str()
    };
    let available = run.terminal_id.is_some() && !terminal(run.status);
    let mut live_output = json!({
        "available": available,
        "source": "terminal_snapshot",
        "ordering": "oldest_to_newest",
        "line_limit": 200,
        "char_limit": 4096,
        "retrieval_tool": "get_agent_live_output",
    });
    if !available {
        live_output["reason"] = json!(if terminal(run.status) {
            "run_terminal"
        } else {
            "terminal_unavailable"
        });
    }
    serde_json::Map::from_iter([
        ("run_id".into(), json!(run.id)),
        ("status".into(), json!(status)),
        ("result".into(), json!(result)),
        ("error".into(), json!(run.error)),
        ("provider".into(), json!(run.provider)),
        ("model".into(), json!(run.model)),
        ("started_at".into(), json!(timestamp(run.started_at))),
        ("completed_at".into(), json!(timestamp(run.completed_at))),
        (
            "result_at".into(),
            json!(timestamp(
                result
                    .filter(|value| !value.is_empty())
                    .map(|_| run.updated_at)
            )),
        ),
        ("child_session_id".into(), json!(run.child_session_id)),
        ("terminal_reason".into(), json!(run.terminal_reason)),
        ("live_output".into(), live_output),
    ])
}

fn timestamp(value: Option<SystemTime>) -> Option<String> {
    value.map(|stamp| DateTime::<Utc>::from(stamp).to_rfc3339())
}

fn failure(code: &'static str, error: &'static str) -> Value {
    json!({"success": false, "error": error, "error_code": code})
}

fn headless(provider: &str) -> Value {
    json!({
        "success": false,
        "error": format!("wait_for_agent ends the turn to wait, and this {provider} agent run is headless: the CLI exits when the turn yields, so the wake payload would have no process to resume."),
        "error_code": "headless_agent_run",
        "retry_guidance": "Do not call a wait_for_* tool again in this run, and do not end the turn. A run this session spawned reports its result as a completion notification attached to a later tool result. Finish any remaining work, then keep the turn open with short bounded shell waits, each under a minute, until it arrives.",
    })
}
