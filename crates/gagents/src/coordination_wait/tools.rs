//! Dormant tool bodies for coordination waits.

use chrono::SecondsFormat;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CoordinationWait, CoordinationWaits, WaitError, WaitOutcome};

/// Python's `coordination_wait_payload`, field for field.
pub fn coordination_wait_payload(owner: Uuid, wait: &CoordinationWait) -> Value {
    // Python's isoformat drops the fraction only when it is zero.
    let precision = if wait.expires_at.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    let waiting = wait.outcome == WaitOutcome::Waiting;
    json!({
        "success": true,
        "wait_id": wait.id,
        "owner_session_id": owner.to_string(),
        "outcome": outcome_name(wait.outcome),
        "completed": !waiting,
        "notification_registered": waiting,
        "expires_at": wait.expires_at.to_rfc3339_opts(precision, false),
        "matched_status": wait.matched_status,
        "message_id": wait.message_id,
    })
}

/// The `cancel_coordination_wait` tool body for the admitted caller session.
pub async fn cancel_coordination_wait(
    pool: &Pool,
    session: Option<Uuid>,
    wait_id: &str,
) -> Result<Value, DomainError> {
    let Some(waiter) = session else {
        return Ok(refusal("Cancellation requires an active session"));
    };
    match CoordinationWaits(pool)
        .cancel_delivery(wait_id, waiter)
        .await
    {
        Ok(delivery) => Ok(coordination_wait_payload(delivery.owner, &delivery.wait)),
        Err(WaitError::NotOwned) => {
            Ok(refusal("Coordination wait does not belong to this session"))
        }
        Err(error) => Err(DomainError::internal(error)),
    }
}

fn refusal(error: &str) -> Value {
    json!({"success": false, "error": error})
}

fn outcome_name(outcome: WaitOutcome) -> &'static str {
    match outcome {
        WaitOutcome::Waiting => "waiting",
        WaitOutcome::Released => "released",
        WaitOutcome::Replied => "replied",
        WaitOutcome::StatusMatched => "status_matched",
        WaitOutcome::OwnerEnded => "owner_ended",
        WaitOutcome::Cancelled => "cancelled",
        WaitOutcome::Timeout => "timeout",
    }
}
