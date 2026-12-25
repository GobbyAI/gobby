//! Dormant owner for native hook tool progress.

use chrono::Utc;
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{ProgressEvent, classify_tool_call, classify_tool_start, record_event};
use crate::transcripts::parser::truthy;

/// Record a start for the session resolved by hook admission.
pub async fn record_tool_start(
    pool: Option<&Pool>,
    session_id: Uuid,
    tool_name: &str,
    data: &Value,
    call_id: Option<&str>,
) {
    let Some(pool) = pool else {
        return;
    };
    let empty_input = Value::Object(Map::new());
    let input = data.get("tool_input").unwrap_or(&empty_input);
    let progress = classify_tool_start(tool_name, input, Utc::now());
    persist(pool, session_id, call_id, progress).await;
}

/// Record a completion for the session resolved by hook admission.
pub async fn record_tool_completion(
    pool: Option<&Pool>,
    session_id: Uuid,
    tool_name: &str,
    data: &Value,
    call_id: Option<&str>,
) {
    let Some(pool) = pool else {
        return;
    };
    let empty_input = Value::Object(Map::new());
    let input = data.get("tool_input").unwrap_or(&empty_input);
    let result = data
        .get("tool_output")
        .filter(|value| truthy(value))
        .or_else(|| data.get("tool_response").filter(|value| truthy(value)))
        .unwrap_or(&data["tool_result"]);
    let progress = classify_tool_call(tool_name, input, result, Utc::now());
    persist(pool, session_id, call_id, progress).await;
}

async fn persist(pool: &Pool, session_id: Uuid, call_id: Option<&str>, progress: ProgressEvent) {
    let kind = progress.kind;
    if let Err(error) = record_event(pool, session_id, call_id, progress).await {
        tracing::warn!(
            target: "gobby.sessions",
            %session_id,
            progress_kind = kind.as_str(),
            error_class = ?error.class(),
            "Failed to record autonomous tool progress"
        );
    }
}
