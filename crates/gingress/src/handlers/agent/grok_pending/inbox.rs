//! Pending-inbox decisions for an already-resolved session.

use gobby_core::{postgres_pool::Pool, session_variables::SessionVariableError};
use uuid::Uuid;

use super::QueueCodecError;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PendingInboxDecision {
    Retain,
    Requeued,
}

#[derive(Debug)]
pub enum PendingContextError {
    Storage(SessionVariableError),
    Codec(QueueCodecError),
}

pub async fn decide_pending_inbox_for_session(
    _pool: &Pool,
    _session_id: Uuid,
    _envelope_id: &str,
    _age_seconds: f64,
) -> Result<Option<PendingInboxDecision>, PendingContextError> {
    Ok(None)
}

#[cfg(test)]
use serde_json::{Map, Value};

#[cfg(test)]
fn classify_pending_delivery(
    _delivery: Option<&Value>,
    _envelope_id: &str,
    _age_seconds: f64,
) -> Result<Option<PendingInboxDecision>, QueueCodecError> {
    Ok(None)
}

#[cfg(test)]
fn requeue_current(
    _variables: &mut Map<String, Value>,
    _envelope_id: &str,
) -> (Result<Option<PendingInboxDecision>, QueueCodecError>, bool) {
    (Ok(None), false)
}

#[cfg(test)]
mod tests;
