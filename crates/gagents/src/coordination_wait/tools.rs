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

/// The `wait_for_coordination` arguments, with Python's defaults.
#[derive(Clone, Debug)]
pub struct WaitArguments {
    pub owner_session: Option<String>,
    pub coordination_key: Option<String>,
    pub statuses: Option<Vec<String>>,
    pub reply: bool,
    pub background_task_id: Option<String>,
    pub timeout: f64,
    pub brief: bool,
}

impl Default for WaitArguments {
    fn default() -> Self {
        Self {
            owner_session: None,
            coordination_key: None,
            statuses: None,
            reply: false,
            background_task_id: None,
            timeout: 900.0,
            brief: true,
        }
    }
}

/// The admitted caller of `wait_for_coordination`.
#[derive(Clone, Copy, Debug)]
pub struct WaitCaller<'a> {
    pub session: Uuid,
    /// The caller's project, which scopes `#N` owner references.
    pub project: Option<Uuid>,
    /// The provider of this session's agent run when that run is headless.
    pub headless_provider: Option<&'a str>,
}

/// The `wait_for_coordination` tool body for the admitted caller session.
pub async fn wait_for_coordination(
    pool: &Pool,
    caller: Option<WaitCaller<'_>>,
    arguments: WaitArguments,
) -> Result<Value, DomainError> {
    let _ = (pool, caller, arguments);
    Ok(Value::Null)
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
