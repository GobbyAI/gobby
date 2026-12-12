//! Found-work activity and owner-handoff capture (workflows/found_work_gate.py:186-215).

use gobby_core::tool_outcomes::hook_event_tool_outcome;
use serde_json::{Map, Value};

use super::ObserverResult;
use crate::event::{HookEvent, HookEventType};
use crate::normalize::is_shell_tool;
use crate::normalize::segments::truthy;

const REVISION: &str = "_found_work_activity_revision";

/// After a tool, an MCP or shell call bumps the activity revision, and a gobby-agents
/// send_message that succeeds marks the turn's owner handoff. The dispatcher runs the capture
/// after a tool only (observer_dispatch.py:138-158).
pub(super) fn observe(event: &HookEvent, variables: &Map<String, Value>) -> ObserverResult {
    if event.event_type != HookEventType::AfterTool {
        return ObserverResult::Unchanged;
    }
    let data = &event.data;
    let server = data.get("mcp_server");
    let shell = data
        .get("tool_name")
        .and_then(Value::as_str)
        .is_some_and(is_shell_tool);
    if !server.is_some_and(truthy) && !shell {
        return ObserverResult::Unchanged;
    }
    let Some(revision) = next_revision(variables.get(REVISION)) else {
        return ObserverResult::Failed;
    };
    let mut changes = Map::from_iter([(REVISION.into(), revision)]);
    if server.and_then(Value::as_str) == Some("gobby-agents")
        && data.get("mcp_tool").and_then(Value::as_str) == Some("send_message")
    {
        // Python's normalize_tool_outcome also writes the outcome into the event; as in the
        // commit observer, the native read writes nothing.
        let outcome = hook_event_tool_outcome(
            &Value::Object(data.clone()),
            &Value::Object(event.metadata.clone()),
        );
        if outcome.succeeded() == Some(true) {
            changes.insert("_found_work_owner_handoff_turn".into(), Value::Bool(true));
        }
    }
    ObserverResult::Changed(changes)
}

/// `int(revision) + 1 if isinstance(revision, int) else 1` (:198-201). Python's bool is an
/// int. A held integer past `u64` has no JSON value here, so its increment is an observer
/// failure where Python's big int would count on.
fn next_revision(held: Option<&Value>) -> Option<Value> {
    match held {
        Some(Value::Bool(held)) => Some(Value::from(u64::from(*held) + 1)),
        Some(Value::Number(held)) => match (held.as_i64(), held.as_u64()) {
            (Some(held), _) if held < i64::MAX => Some(Value::from(held + 1)),
            (_, Some(held)) => held.checked_add(1).map(Value::from),
            // A float is no int.
            _ => Some(Value::from(1)),
        },
        _ => Some(Value::from(1)),
    }
}
