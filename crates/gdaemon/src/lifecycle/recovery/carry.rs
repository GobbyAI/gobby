//! The barrier carry: the drain's and the classification's replies decoded, the
//! classification's params built from the drain, and the class of a failed recovery call.
//!
//! A reply that does not decode is always `ProtocolViolation::Malformed`.

use gobby_core::recovery_step::{BarrierOutcome, DrainFields};
use serde_json::Value;

use crate::lifecycle::worker_handshake::{ProtocolViolation, WorkerCallError};

/// Decodes the drain's reply to its seven fields; the `_type` tag is dropped.
pub fn decode_drain(_value: &Value) -> Result<DrainFields, ProtocolViolation> {
    Err(ProtocolViolation::Malformed)
}

/// Decodes the classification's reply. Both queued keys are required.
pub fn decode_outcome(_value: &Value) -> Result<BarrierOutcome, ProtocolViolation> {
    Err(ProtocolViolation::Malformed)
}

/// Decodes the readiness op's reply, which is a JSON boolean.
pub fn decode_ready(_value: &Value) -> Result<bool, ProtocolViolation> {
    Err(ProtocolViolation::Malformed)
}

/// The classification's params: exactly the drain's seven fields.
pub fn classification_params(_drain: &DrainFields) -> Value {
    Value::Null
}

/// What a failed recovery call does to the order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallClass {
    /// The slot failed, and the order continues.
    SlotFailed,
    /// The worker's start failed, and it is replaced.
    Crash,
}

/// The class of a failed recovery call.
pub fn classify(_error: &WorkerCallError) -> CallClass {
    CallClass::SlotFailed
}
