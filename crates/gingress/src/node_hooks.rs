//! The hub's answers to a node's hook replay question and receipt requests
//! (`POST /api/nodes/hooks/replay` and `POST /api/nodes/receipts`, Python `node_hooks.py`).
//!
//! The hooks family's claim rows serve both routes while that family runs Native (its default
//! backend stays Proxy until the flip). The caller's machine is only the machine of the API
//! key the front door verified, never a header or the body. Both identity refusals come
//! before the body is read, and the body is validated before any read.

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, Response, StatusCode};
use gobby_core::admission::{self, Admission, Caller};
use gobby_core::family::FamilyContext;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::hook_responses as answer;
use crate::receipt_settlement::{acknowledge_node_receipt, release_node_receipt};

/// The replay route's path.
pub const REPLAY_PATH: &str = "/api/nodes/hooks/replay";
/// The receipts route's path.
pub const RECEIPTS_PATH: &str = "/api/nodes/receipts";
use crate::replay_decision::{ArchiveTarget, ReplayRequest, decide_replay};

/// Settles the call ended by an authenticated envelope the hub has archived.
pub trait ArchiveCall: Send + Sync {
    fn close<'a>(
        &'a self,
        envelope: &'a Value,
        target: ArchiveTarget,
    ) -> BoxFut<'a, anyhow::Result<()>>;
}

/// The native hook door's archive settlement capability.
#[derive(Clone)]
pub struct ArchiveCallPort(pub Arc<dyn ArchiveCall>);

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
/// A receipt request is four scalar fields, under 200 bytes from a node's sender
/// (`nodes/hooks/receipts.rs`); 64 KiB allows any whitespace without letting a node's key make
/// the hub buffer more.
const MAX_RECEIPT_BODY_BYTES: usize = 64 * 1024;
const RECEIPT_FIELDS: [&str; 4] = ["v", "op", "receipt_id", "delivery_generation"];

/// Answers a request the hooks family claimed on [`REPLAY_PATH`] or [`RECEIPTS_PATH`].
///
/// The caller's machine is the verified API key's, parsed as a UUID; every other admission,
/// and a key whose machine is not a UUID, has no node identity. An unreadable hub machine id
/// answers 500 before anything else, as nothing can be decided without it.
pub async fn serve(context: &FamilyContext, request: Request<Body>) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let Some(hub) = read_machine_id_from_home(context.home())
        .ok()
        .and_then(|id| Uuid::parse_str(&id).ok())
    else {
        tracing::warn!("Could not read the hub machine id for a node hook route");
        return answer::detail(StatusCode::INTERNAL_SERVER_ERROR, "hub_machine_unavailable");
    };
    let caller = match admission::of(&parts) {
        Admission::Admitted(Caller::ApiKey { machine_id, .. }) => Uuid::parse_str(machine_id).ok(),
        _ => None,
    };
    let pool = context.serve_pool();
    let (status, value) = if parts.uri.path() == REPLAY_PATH {
        let archive = context.extension::<ArchiveCallPort>();
        replay_with_archive(pool.as_deref(), hub, caller, body, archive.as_deref()).await
    } else {
        receipts(pool.as_deref(), hub, caller, body).await
    };
    answer::json(status, &value)
}

/// Decide one replay request from `caller_machine`, the resolved key's machine (`None`
/// without a resolved key), as `(status, JSON body)`. An absent pool answers 500 after the
/// identity and body checks.
pub async fn replay(
    pool: Option<&Pool>,
    hub_machine: Uuid,
    caller_machine: Option<Uuid>,
    body: Body,
) -> (StatusCode, Value) {
    replay_with_archive(pool, hub_machine, caller_machine, body, None).await
}

async fn replay_with_archive(
    pool: Option<&Pool>,
    hub_machine: Uuid,
    caller_machine: Option<Uuid>,
    body: Body,
    archive: Option<&ArchiveCallPort>,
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
    let Some(pool) = pool else {
        return storage_unavailable();
    };
    let decided = decide_replay(pool, hub_machine, machine, request).await;
    if let Some(target) = decided.archive_target {
        let closed = match (archive, body.get("envelope")) {
            (Some(port), Some(envelope)) => port.0.close(envelope, target).await.is_ok(),
            _ => false,
        };
        if !closed {
            return (
                StatusCode::OK,
                json!({"disposition": "retain", "detail": "archive_settlement_unavailable"}),
            );
        }
    }
    (
        StatusCode::OK,
        json!({"disposition": decided.disposition, "detail": decided.detail}),
    )
}

/// Python's version check, then its strict `ReplayRequest`: no coercion and no extra field.
fn parse(body: &Map<String, Value>) -> Result<ReplayRequest<'_>, &'static str> {
    version(body)?;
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
///
/// Another machine's receipt, an absent one, and one the operation cannot move all get the
/// operation's refusal body. A storage failure answers 500, as Python's raised error does,
/// and so does an absent pool, after the identity and body checks.
pub async fn receipts(
    pool: Option<&Pool>,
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
    let Ok(Ok(bytes)) =
        tokio::time::timeout(BODY_READ_TIMEOUT, to_bytes(body, MAX_RECEIPT_BODY_BYTES)).await
    else {
        return invalid("invalid_body");
    };
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&bytes) else {
        return invalid("invalid_body");
    };
    let (acknowledge, receipt, generation) = match parse_receipt(&body) {
        Ok(request) => request,
        Err(detail) => return invalid(detail),
    };
    let Some(pool) = pool else {
        return storage_unavailable();
    };
    // The column is a 32-bit integer, so a larger generation names no receipt.
    let generation = i32::try_from(generation).ok();
    if acknowledge {
        let carrying = match generation {
            Some(generation) => acknowledge_node_receipt(pool, machine, receipt, generation).await,
            None => Ok(None),
        };
        match carrying {
            Ok(Some(ids)) => (
                StatusCode::OK,
                json!({"acknowledged": true, "carrying_envelope_ids": ids}),
            ),
            Ok(None) => (
                StatusCode::OK,
                json!({"acknowledged": false, "carrying_envelope_ids": []}),
            ),
            Err(error) => settlement_failed(error),
        }
    } else {
        let released = match generation {
            Some(generation) => release_node_receipt(pool, machine, receipt, generation).await,
            None => Ok(false),
        };
        match released {
            Ok(released) => (StatusCode::OK, json!({"released": released})),
            Err(error) => settlement_failed(error),
        }
    }
}

/// Python's version check, then its strict `ReceiptRequest`: whether the operation is an
/// acknowledgment, the receipt id and the delivery generation.
fn parse_receipt(body: &Map<String, Value>) -> Result<(bool, Uuid, u64), &'static str> {
    version(body)?;
    if body
        .keys()
        .any(|key| !RECEIPT_FIELDS.contains(&key.as_str()))
    {
        return Err("invalid_body");
    }
    let acknowledge = match body.get("op") {
        Some(Value::String(op)) if op == "ack" => true,
        Some(Value::String(op)) if op == "release" => false,
        _ => return Err("invalid_body"),
    };
    let receipt = body
        .get("receipt_id")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or("invalid_body")?;
    let generation = match body.get("delivery_generation") {
        Some(Value::Number(generation)) => {
            generation.as_u64().filter(|generation| *generation >= 1)
        }
        _ => None,
    }
    .ok_or("invalid_body")?;
    Ok((acknowledge, receipt, generation))
}

/// Python's `_body` version gate: an integer other than 1 is unsupported; any other value, or
/// none, is an invalid body.
fn version(body: &Map<String, Value>) -> Result<(), &'static str> {
    match body.get("v") {
        Some(Value::Number(v)) if v.is_i64() || v.is_u64() => {
            if v.as_u64() == Some(1) {
                Ok(())
            } else {
                Err("unsupported_version")
            }
        }
        _ => Err("invalid_body"),
    }
}

/// Storage error text can carry row values, so the log line stays fixed.
fn settlement_failed(_error: anyhow::Error) -> (StatusCode, Value) {
    tracing::warn!("Could not settle a node delivery receipt");
    refusal(
        StatusCode::INTERNAL_SERVER_ERROR,
        "receipt_settlement_failed",
    )
}

fn storage_unavailable() -> (StatusCode, Value) {
    tracing::warn!("No hub storage pool for a node hook route");
    refusal(StatusCode::INTERNAL_SERVER_ERROR, "hub_storage_unavailable")
}

fn refusal(status: StatusCode, detail: &str) -> (StatusCode, Value) {
    (status, json!({"detail": detail}))
}

fn invalid(detail: &str) -> (StatusCode, Value) {
    refusal(StatusCode::UNPROCESSABLE_ENTITY, detail)
}
