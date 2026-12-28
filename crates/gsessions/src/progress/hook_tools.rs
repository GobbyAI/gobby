//! Dormant owner for native hook tool progress.

use chrono::Utc;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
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
    // A lost start is only logged: no replay of a before-tool hook records it.
    let _logged = persist(pool, session_id, call_id, progress).await;
}

/// Record a completion for the session resolved by hook admission. The caller keeps the hook
/// for a replay when this fails. A row refused for good is only logged: no replay can store it.
pub async fn record_tool_completion(
    pool: Option<&Pool>,
    session_id: Uuid,
    tool_name: &str,
    data: &Value,
    call_id: Option<&str>,
) -> Result<(), DomainError> {
    let Some(pool) = pool else {
        return Ok(());
    };
    let empty_input = Value::Object(Map::new());
    let input = data.get("tool_input").unwrap_or(&empty_input);
    let result = data
        .get("tool_output")
        .filter(|value| truthy(value))
        .or_else(|| data.get("tool_response").filter(|value| truthy(value)))
        .unwrap_or(&data["tool_result"]);
    let progress = classify_tool_call(tool_name, input, result, Utc::now());
    match persist(pool, session_id, call_id, progress).await {
        Err(error) if error.class() == DomainErrorClass::Validation => Ok(()),
        recorded => recorded,
    }
}

async fn persist(
    pool: &Pool,
    session_id: Uuid,
    call_id: Option<&str>,
    progress: ProgressEvent,
) -> Result<(), DomainError> {
    let kind = progress.kind;
    let recorded = record_event(pool, session_id, call_id, progress).await;
    if let Err(error) = &recorded {
        tracing::warn!(
            target: "gobby.sessions",
            %session_id,
            progress_kind = kind.as_str(),
            error_class = ?error.class(),
            "Failed to record autonomous tool progress"
        );
    }
    recorded.map(drop)
}
