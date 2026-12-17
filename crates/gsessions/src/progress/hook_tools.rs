//! Dormant owner for native hook tool progress.

use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

/// Record a start for the session resolved by hook admission.
pub async fn record_tool_start(
    _pool: Option<&Pool>,
    _session_id: Uuid,
    _tool_name: &str,
    _data: &Value,
) {
}

/// Record a completion for the session resolved by hook admission.
pub async fn record_tool_completion(
    _pool: Option<&Pool>,
    _session_id: Uuid,
    _tool_name: &str,
    _data: &Value,
) {
}
