//! The barrier carry: the drain's and the classification's replies decoded, the
//! classification's params built from the drain, each consumer's params built from the
//! carried outcome, the tracker records of a step's reply, and the class of a failed recovery
//! call.
//!
//! A reply that does not decode is always `ProtocolViolation::Malformed`.

use gobby_core::recovery_step::{BarrierOutcome, DrainFields};
use serde::Deserialize;
use serde_json::Value;

use crate::lifecycle::worker_handshake::{ProtocolViolation, WorkerCallError};

/// The tag the worker's encoder adds to a dataclass result.
const TYPE_TAG: &str = "_type";

/// Decodes the drain's reply to its seven fields; the `_type` tag is dropped.
pub fn decode_drain(value: &Value) -> Result<DrainFields, ProtocolViolation> {
    let mut fields = value
        .as_object()
        .ok_or(ProtocolViolation::Malformed)?
        .clone();
    fields.remove(TYPE_TAG);
    serde_json::from_value(Value::Object(fields)).map_err(|_| ProtocolViolation::Malformed)
}

/// Decodes the classification's reply. Both queued keys are required, and every id list is
/// sorted.
pub fn decode_outcome(value: &Value) -> Result<BarrierOutcome, ProtocolViolation> {
    let mut outcome: BarrierOutcome =
        serde_json::from_value(value.clone()).map_err(|_| ProtocolViolation::Malformed)?;
    outcome.excluded_session_ids.sort();
    outcome.queued_run_ids.sort();
    outcome.queued_session_ids.sort();
    Ok(outcome)
}

/// Decodes the readiness op's reply, which is a JSON boolean.
pub fn decode_ready(value: &Value) -> Result<bool, ProtocolViolation> {
    value.as_bool().ok_or(ProtocolViolation::Malformed)
}

/// The classification's params: exactly the drain's seven fields.
pub fn classification_params(drain: &DrainFields) -> Value {
    serde_json::to_value(drain).unwrap_or(Value::Null)
}

/// The session step's params: the restart horizon, the outcome's exclusions, and
/// `recovery_safe`, which is true only when the outcome is safe and the barrier is complete.
pub fn session_params(outcome: &BarrierOutcome, complete: Option<bool>, horizon_ms: i64) -> Value {
    serde_json::json!({
        "restart_horizon_ms": horizon_ms,
        "excluded_session_ids": outcome.excluded_session_ids,
        "recovery_safe": outcome.session_recovery_safe && complete == Some(true),
    })
}

/// The handoff step's params: the barrier's completeness and, after a complete barrier, the
/// queued children to hold.
pub fn hold_params(complete: Option<bool>, queued_session_ids: &[String]) -> Value {
    if complete == Some(true) {
        serde_json::json!({ "barrier_complete": true, "held_session_ids": queued_session_ids })
    } else {
        serde_json::json!({ "barrier_complete": false, "held_session_ids": [] })
    }
}

/// The wake and completion steps' params: the queued children to hold.
pub fn queued_hold_params(queued_session_ids: &[String]) -> Value {
    serde_json::json!({ "held_session_ids": queued_session_ids })
}

/// The agent-run step's params. After a complete barrier every active run is reconciled
/// except the queued ones; otherwise no run is.
pub fn agent_run_params(complete: Option<bool>, queued_run_ids: &[String]) -> Value {
    if complete == Some(true) {
        serde_json::json!({ "run_ids": null, "excluded_run_ids": queued_run_ids })
    } else {
        serde_json::json!({ "run_ids": [], "excluded_run_ids": [] })
    }
}

/// The monitor step's params: the barrier's completeness alone.
pub fn barrier_complete_params(complete: Option<bool>) -> Value {
    serde_json::json!({ "barrier_complete": complete == Some(true) })
}

/// The tracker records a step's reply carries for the startup row.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct StepRecords {
    /// The names recorded as completed, in order.
    pub completed: Vec<String>,
    /// Each failed record's name and Python text, in order.
    pub errors: Vec<(String, String)>,
}

/// Decodes a `{completed, errors}` reply.
pub fn decode_records(value: &Value) -> Result<StepRecords, ProtocolViolation> {
    serde_json::from_value(value.clone()).map_err(|_| ProtocolViolation::Malformed)
}

/// What a failed recovery call does to the order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallClass {
    /// The slot failed, and the order continues.
    SlotFailed,
    Fenced,
    /// The worker's start failed, and it is replaced.
    Crash,
}

/// The class of a failed recovery call. An op that ran and failed, or a refusal, fails its
/// slot. A lost reply, a protocol violation, an oversized request or a missing credential is a
/// crash.
pub fn classify(error: &WorkerCallError) -> CallClass {
    match error {
        WorkerCallError::OpFailed(_) | WorkerCallError::Refused(_) => CallClass::SlotFailed,
        WorkerCallError::Fenced(_) => CallClass::Fenced,
        WorkerCallError::CredentialMissing
        | WorkerCallError::RequestTooLarge { .. }
        | WorkerCallError::Unknown(_)
        | WorkerCallError::Protocol(_) => CallClass::Crash,
    }
}
