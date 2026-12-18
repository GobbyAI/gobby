//! Dormant tool bodies for coordination waits.

use chrono::SecondsFormat;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use gobby_sessions::refs::resolve_session_ref;

use super::{
    CoordinationWait, CoordinationWaits, WaitCondition, WaitError, WaitOutcome, WaitRequest,
};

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
    let Some(caller) = caller else {
        return Ok(refusal(
            "Coordination waits require active session services",
        ));
    };
    if let Some(provider) = caller.headless_provider {
        return Ok(headless_refusal(provider));
    }
    let owner = if arguments.background_task_id.is_some() {
        if arguments.owner_session.is_some() {
            return Ok(refusal(
                "Omit owner_session with background_task_id: you own it",
            ));
        }
        caller.session
    } else {
        let resolved = resolve_owner(
            pool,
            caller,
            arguments.owner_session.as_deref(),
            arguments.reply,
        )
        .await
        .map_err(DomainError::internal)?;
        match resolved {
            Ok(owner) => owner,
            Err(error) => return Ok(refusal(&error)),
        }
    };
    let statuses: Option<Vec<&str>> = arguments
        .statuses
        .as_ref()
        .map(|statuses| statuses.iter().map(String::as_str).collect());
    let condition = match (
        arguments.coordination_key.as_deref(),
        statuses.as_deref(),
        arguments.reply,
        arguments.background_task_id.as_deref(),
    ) {
        (Some(key), None, false, None) => WaitCondition::Key(key),
        (None, Some(statuses), false, None) => WaitCondition::Statuses(statuses),
        (None, None, true, None) => WaitCondition::Reply,
        (None, None, false, Some(task)) => WaitCondition::Background(task),
        _ => {
            return Ok(refusal(
                "Provide exactly one of coordination_key, statuses, reply, or background_task_id",
            ));
        }
    };
    let request = WaitRequest {
        waiter: caller.session,
        owner,
        condition,
        timeout_seconds: arguments.timeout,
    };
    let wait = match CoordinationWaits(pool).register(request).await {
        Ok(wait) => wait,
        Err(error) => match register_refusal(&error, condition) {
            Some(text) => return Ok(refusal(text)),
            None => return Err(DomainError::internal(error)),
        },
    };
    let payload = coordination_wait_payload(owner, &wait);
    if !arguments.brief {
        return Ok(payload);
    }
    // The caller knows its own identity and the owner; match fields appear only once
    // the wait has matched.
    let mut brief = json!({
        "wait_id": payload["wait_id"],
        "outcome": payload["outcome"],
        "expires_at": payload["expires_at"],
    });
    for field in ["matched_status", "message_id"] {
        if !payload[field].is_null() {
            brief[field] = payload[field].clone();
        }
    }
    Ok(brief)
}

/// Python's `_resolve_owner`: an explicit reference in the caller's project, else a
/// reply wait's spawning parent. The inner error is Python's refusal text.
async fn resolve_owner(
    pool: &Pool,
    caller: WaitCaller<'_>,
    owner_session: Option<&str>,
    reply: bool,
) -> Result<Result<Uuid, String>, WaitError> {
    if owner_session.is_none() && !reply {
        return Ok(Err("owner_session is required".to_owned()));
    }
    pool.transaction(None, async |tx| {
        if let Some(reference) = owner_session {
            return Ok(resolve_session_ref(tx, reference, caller.project)
                .await?
                .or_python_error(reference, caller.project));
        }
        let parent: Option<Uuid> = match tx
            .query_opt(
                "SELECT parent_session_id FROM sessions WHERE id = $1",
                &[&caller.session],
            )
            .await?
        {
            Some(row) => row.try_get(0)?,
            None => None,
        };
        Ok(parent.ok_or_else(|| {
            "This session has no parent to reply; name owner_session instead".to_owned()
        }))
    })
    .await
}

/// Python's `ValueError` text for a registration the storage refused.
fn register_refusal(error: &WaitError, condition: WaitCondition<'_>) -> Option<&'static str> {
    Some(match (error, condition) {
        (WaitError::InvalidCondition, WaitCondition::Background(_)) => {
            "background_task_id must contain 1–256 characters"
        }
        (WaitError::InvalidCondition, WaitCondition::Statuses(_)) => {
            "statuses must be a nonempty set of canonical session statuses"
        }
        (WaitError::InvalidCondition, _) => "coordination_key must contain 1–256 characters",
        (WaitError::InvalidTimeout, _) => {
            "timeout must be greater than zero and at most 3600 seconds"
        }
        (WaitError::InvalidOwner, WaitCondition::Background(_)) => {
            "A background task wait's owner must be the waiting session"
        }
        (WaitError::InvalidOwner, _) => "The coordination owner must be another session",
        (WaitError::MissingOwner, _) => "Coordination owner session does not exist",
        (WaitError::MissingWaiter, _) => "Waiting session does not exist",
        (WaitError::NotOwned | WaitError::Unavailable, _) => return None,
    })
}

/// Python's `headless_wait_refusal` for `wait_for_coordination`.
fn headless_refusal(provider: &str) -> Value {
    json!({
        "success": false,
        "error": format!(
            "wait_for_coordination ends the turn to wait, and this {provider} agent run is \
             headless: the CLI exits when the turn yields, so the wake payload would have no \
             process to resume."
        ),
        "error_code": "headless_agent_run",
        "retry_guidance": "Do not call a wait_for_* tool again in this run. Send the other \
                           session a durable message with gobby-agents:send_message, keep \
                           working in this turn, and read any reply from a later tool result.",
    })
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
