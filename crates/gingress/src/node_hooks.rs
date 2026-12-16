//! The hub's answer to a node's hook replay question (`POST /api/nodes/hooks/replay`, Python
//! `node_hooks.py:23-62,113-127`).
//!
//! Dormant: no route family registers it until the flip, which also supplies the caller's
//! machine from the API key the front door resolved and the hub's own machine. Both identity
//! refusals come before the body is read, and the body is validated before any read.

use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::StatusCode;
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::replay_decision::{ReplayRequest, decide_replay};

/// The largest request a node sends. Its drain (`nodes/hooks/drain.rs`) admits a spool file of
/// at most 16 MiB, parses it, re-serializes it and wraps it with the request fields.
/// Re-serialization only drops whitespace and escapes, except that a number written in
/// exponent form expands: `9e15,` (5 bytes) becomes `9000000000000000.0,` (19 bytes). So the
/// envelope grows less than fourfold, and 64 KiB covers the wrapper. A node's key does not
/// entitle it to make the hub buffer an unbounded body.
const MAX_BODY_BYTES: usize = 4 * 16 * 1024 * 1024 + 64 * 1024;
/// The node hook door's read timeout, for the same envelope: a stalled sender cannot hold the
/// handler open.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);
const FIELDS: [&str; 6] = [
    "v",
    "envelope_id",
    "envelope",
    "age_seconds",
    "processed",
    "live",
];

/// Decide one replay request from `caller_machine`, the resolved key's machine (`None`
/// without a resolved key), as `(status, JSON body)`.
pub async fn replay(
    pool: &Pool,
    hub_machine: Uuid,
    caller_machine: Option<Uuid>,
    body: Body,
) -> (StatusCode, Value) {
    let Some(machine) = caller_machine else {
        return refusal(StatusCode::FORBIDDEN, "node_identity_required");
    };
    if machine == hub_machine {
        return refusal(StatusCode::FORBIDDEN, "machine_is_local");
    }
    // A body that is too large, slow or cut short gets the same fixed answer as bad JSON.
    let Ok(Ok(bytes)) =
        tokio::time::timeout(BODY_READ_TIMEOUT, to_bytes(body, MAX_BODY_BYTES)).await
    else {
        return invalid("invalid_body");
    };
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&bytes) else {
        return invalid("invalid_body");
    };
    let request = match parse(&body) {
        Ok(request) => request,
        Err(detail) => return invalid(detail),
    };
    let decided = decide_replay(pool, hub_machine, machine, request).await;
    (
        StatusCode::OK,
        json!({"disposition": decided.disposition, "detail": decided.detail}),
    )
}

/// Python's version check, then its strict `ReplayRequest`: no coercion and no extra field.
fn parse(body: &Map<String, Value>) -> Result<ReplayRequest<'_>, &'static str> {
    match body.get("v") {
        Some(Value::Number(v)) if v.is_i64() || v.is_u64() => {
            if v.as_u64() != Some(1) {
                return Err("unsupported_version");
            }
        }
        _ => return Err("invalid_body"),
    }
    if body.keys().any(|key| !FIELDS.contains(&key.as_str())) {
        return Err("invalid_body");
    }
    let (
        Some(Value::String(envelope_id)),
        Some(Value::Object(envelope)),
        Some(Value::Number(age)),
        Some(Value::Bool(processed)),
        Some(Value::Bool(live)),
    ) = (
        body.get("envelope_id"),
        body.get("envelope"),
        body.get("age_seconds"),
        body.get("processed"),
        body.get("live"),
    )
    else {
        return Err("invalid_body");
    };
    let age_seconds = age
        .as_f64()
        .filter(|age| age.is_finite() && *age >= 0.0)
        .ok_or("invalid_body")?;
    Ok(ReplayRequest {
        envelope_id,
        envelope,
        age_seconds,
        processed: *processed,
        live: *live,
    })
}

/// Acknowledge or release one delivery receipt for `caller_machine` (`POST /api/nodes/receipts`,
/// Python `node_hooks.py:33-38,65-108,130-134`), as `(status, JSON body)`.
pub async fn receipts(
    _pool: &Pool,
    _hub_machine: Uuid,
    _caller_machine: Option<Uuid>,
    _body: Body,
) -> (StatusCode, Value) {
    (StatusCode::NOT_IMPLEMENTED, Value::Null)
}

fn refusal(status: StatusCode, detail: &str) -> (StatusCode, Value) {
    (status, json!({"detail": detail}))
}

fn invalid(detail: &str) -> (StatusCode, Value) {
    refusal(StatusCode::UNPROCESSABLE_ENTITY, detail)
}
