//! The hub's answer to a node's hook replay question (`POST /api/nodes/hooks/replay`).
//!
//! Dormant: no route family registers it until the flip, which also supplies the caller's
//! machine from the API key the front door resolved and the hub's own machine.

use axum::body::Body;
use axum::http::StatusCode;
use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

/// Decide one replay request from `caller_machine`, the resolved key's machine (`None`
/// without a resolved key), as `(status, JSON body)`.
pub async fn replay(
    _pool: &Pool,
    _hub_machine: Uuid,
    _caller_machine: Option<Uuid>,
    _body: Body,
) -> (StatusCode, Value) {
    (StatusCode::NOT_IMPLEMENTED, Value::Null)
}
