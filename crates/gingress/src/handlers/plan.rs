//! Pure projection for terminal-epic plan archive requests; no archive effects.

use serde_json::{Map, Value};

use crate::envelope::truthy;

/// Data projected from a resolved event for the eventual plan owner.
#[derive(Debug, Eq, PartialEq)]
pub struct PlanArchiveRequest<'a> {
    pub task_ref: &'a str,
    pub project_id: Option<&'a str>,
    pub reason: String,
}

fn fallback<'a>(
    event: &'a Map<String, Value>,
    primary: &str,
    secondary: &str,
) -> Option<&'a Value> {
    event
        .get(primary)
        .filter(|value| truthy(value))
        .or_else(|| event.get(secondary))
}

fn nonblank(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

/// Extract the ordinary request fields without performing any storage operation.
pub fn plan_archive_request(event: &Map<String, Value>) -> Option<PlanArchiveRequest<'_>> {
    let event_type = fallback(event, "event_type", "type").and_then(Value::as_str);
    let status = event.get("status").and_then(Value::as_str);
    if event_type != Some("task_closed") && status != Some("closed") {
        return None;
    }

    let task_ref = fallback(event, "task_ref", "root_task_ref").and_then(nonblank)?;
    let project_id = event.get("project_id").and_then(nonblank);
    let reason = fallback(event, "closure_reason", "closed_reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
        .map_or_else(|| "closed".to_owned(), |reason| format!("closed-{reason}"));
    Some(PlanArchiveRequest {
        task_ref,
        project_id,
        reason,
    })
}
