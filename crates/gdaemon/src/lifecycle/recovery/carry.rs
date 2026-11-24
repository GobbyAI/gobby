//! The barrier carry: the drain's and the classification's replies decoded, the
//! classification's params built from the drain, and the class of a failed recovery call.
//!
//! A reply that does not decode is always `ProtocolViolation::Malformed`.

use gobby_core::recovery_step::{BarrierOutcome, DrainFields};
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

/// What a failed recovery call does to the order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallClass {
    /// The slot failed, and the order continues.
    SlotFailed,
    /// The worker's start failed, and it is replaced.
    Crash,
}

/// The class of a failed recovery call. An op that ran and failed, or a refusal, fails its
/// slot. A lost reply, a protocol violation, an oversized request or a missing credential is a
/// crash.
pub fn classify(error: &WorkerCallError) -> CallClass {
    match error {
        WorkerCallError::OpFailed(_) | WorkerCallError::Refused(_) => CallClass::SlotFailed,
        WorkerCallError::CredentialMissing
        | WorkerCallError::RequestTooLarge { .. }
        | WorkerCallError::Unknown(_)
        | WorkerCallError::Protocol(_) => CallClass::Crash,
    }
}
