//! Python-compatible queue variables and per-delivery phase state.

use std::fmt;

use serde_json::{Map, Value};

use super::PendingQueue;

pub const BRIEFING_VARIABLE: &str = "grok_pending_briefing";
pub const TURN_CONTEXT_VARIABLE: &str = "grok_pending_turn_context";
pub const DELIVERY_VARIABLE: &str = "grok_pending_delivery";
pub const GROK_PENDING_KEYS: &[&str] = &[BRIEFING_VARIABLE, TURN_CONTEXT_VARIABLE, DELIVERY_VARIABLE];

#[derive(Debug, Eq, PartialEq)]
pub struct QueueCodecError;

impl fmt::Display for QueueCodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("invalid pending context state")
    }
}

impl std::error::Error for QueueCodecError {}

#[derive(Debug)]
pub struct PendingDelivery {
    pub envelope_id: String,
    pub components: PendingQueue,
}

#[derive(Debug, Default)]
pub struct PendingState {
    pub briefing: PendingQueue,
    pub turn_context: PendingQueue,
    pub delivery: Option<PendingDelivery>,
}

impl PendingState {
    pub fn from_variables(_variables: &Map<String, Value>) -> Result<Self, QueueCodecError> {
        Ok(Self::default())
    }

    pub fn write_variables(&self, _variables: &mut Map<String, Value>) -> Result<(), QueueCodecError> {
        Ok(())
    }

    pub fn queue_denial_reason(&mut self, _envelope_id: &str, _reason: String) {}

    pub fn preserve_turn_overflow(&mut self) {}

    pub fn finish_allowing_stop(&mut self) {}

    pub fn requeue_delivery(&mut self, _envelope_id: &str) -> bool {
        false
    }
}

/// Mutate only the queue components represented by one acknowledged receipt.
pub fn acknowledge_variables(
    _variables: &mut Map<String, Value>,
    _represented_ids: &[String],
) -> Result<bool, QueueCodecError> {
    Ok(false)
}

#[cfg(test)]
mod tests;
