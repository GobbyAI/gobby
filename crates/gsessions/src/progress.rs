//! Stored autonomous loop progress.

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressKind {
    ToolCall,
    ToolStarted,
    TestPassed,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ProgressEvent {
    pub kind: ProgressKind,
    pub tool_name: Option<String>,
    pub details: Value,
    pub recorded_at: DateTime<Utc>,
}

pub fn classify_tool_start(
    tool_name: &str,
    _arguments: &Value,
    now: DateTime<Utc>,
) -> ProgressEvent {
    ProgressEvent {
        kind: ProgressKind::ToolStarted,
        tool_name: Some(tool_name.to_owned()),
        details: json!({}),
        recorded_at: now,
    }
}

pub fn classify_tool_call(
    tool_name: &str,
    _arguments: &Value,
    _result: &Value,
    now: DateTime<Utc>,
) -> ProgressEvent {
    ProgressEvent {
        kind: ProgressKind::ToolCall,
        tool_name: Some(tool_name.to_owned()),
        details: json!({}),
        recorded_at: now,
    }
}

pub async fn record_event(
    _pool: &Pool,
    _session_id: Uuid,
    _event: ProgressEvent,
) -> Result<ProgressEvent, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Loop progress storage is not implemented",
    ))
}

pub async fn recent_events(
    _pool: &Pool,
    _session_id: Uuid,
    _limit: u32,
) -> Result<Vec<ProgressEvent>, DomainError> {
    Ok(Vec::new())
}

pub fn is_stagnant(
    _last_event: Option<&ProgressEvent>,
    _progress_since: Option<DateTime<Utc>>,
    _threshold_seconds: f64,
    _awake_seconds_since: impl FnOnce(DateTime<Utc>) -> f64,
) -> bool {
    false
}

pub async fn prune_older_than(_pool: &Pool, _cutoff: DateTime<Utc>) -> Result<u64, DomainError> {
    Ok(0)
}
