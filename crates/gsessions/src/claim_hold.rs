//! The operator hold on a parked seat's task claims, ported from Python's
//! `storage/sessions/_operator_claim_hold.py` and `mcp_proxy/tools/sessions/_claim_hold.py`.

use chrono::{DateTime, Duration, Utc};
use gobby_core::admission::py_strip;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableMutation;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::chat_rows::WEB_CHAT_CLEARED;
use crate::model::{SessionRow, isoformat};
use crate::refs::{SessionReference, resolve_session_ref};
use crate::store::session_row;

const HOLD: &str = "operator_claim_hold";
/// Python's `SESSION_REVIVAL_HORIZON_HOURS`.
const HORIZON: Duration = Duration::hours(24);
/// The only stamp Python's readers admit. Its fixed width makes a text comparison chronological.
const STAMP: &str = "%Y-%m-%dT%H:%M:%S%.6f+00:00";

/// The session that holds `$1` live. A malformed, lapsed or future marker holds nothing.
const LIVE_HOLDER: &str = r"
    SELECT hold ->> 'actor_session_id'
    FROM (SELECT variables -> $2::text AS hold FROM session_variables WHERE session_id = $1) AS sv
    WHERE jsonb_typeof(hold) = 'object'
      AND jsonb_typeof(hold -> 'actor_session_id') = 'string' AND hold ->> 'actor_session_id' <> ''
      AND jsonb_typeof(hold -> 'reason') = 'string' AND hold ->> 'reason' <> ''
      AND hold ->> 'created_at' ~
          '^\d{4}-(0[1-9]|1[0-2])-(0[1-9]|[12]\d|3[01])T([01]\d|2[0-3]):[0-5]\d:[0-5]\d\.\d{6}\+00:00$'
      AND pg_input_is_valid(hold ->> 'created_at', 'timestamptz')
      AND hold ->> 'created_at' >= $3 AND hold ->> 'created_at' <= $4";

/// Deletes the variables of sessions past their revival horizon. A live hold was promised a
/// later expiry, so its row stays until the hold lapses.
pub(crate) async fn delete_expired_variables(
    txn: &Transaction<'_>,
    now: DateTime<Utc>,
) -> Result<u64, TransactionError> {
    let earliest = (now - HORIZON).format(STAMP).to_string();
    let latest = now.format(STAMP).to_string();
    // The holder query's session is the row under deletion, which frees `$1` for `latest`.
    let holder = LIVE_HOLDER
        .replace("$1", "expired.session_id")
        .replace("$4", "$1");
    txn.execute(
        &format!(
            "DELETE FROM session_variables expired USING sessions s
             WHERE expired.session_id = s.id AND s.status IN ('expired', 'deleted')
               AND s.source <> 'system' AND s.updated_at < NOW() - INTERVAL '24 hours'
               AND (s.status <> 'expired' OR s.session_type IS DISTINCT FROM 'web_chat'
                    OR (expired.variables -> $4::text) IS NULL)
               AND NOT EXISTS ({holder})"
        ),
        &[&latest, &HOLD, &earliest, &WEB_CHAT_CLEARED],
    )
    .await
}

fn refusal(code: &str, error: impl Into<String>) -> Value {
    json!({"success": false, "error": error.into(), "error_code": code})
}

/// Places or renews the caller's hold on a seat. The answer is Python's tool result.
pub(crate) async fn hold(
    pool: &Pool,
    caller: Option<&str>,
    target: &str,
    reason: &str,
) -> Result<Value, TransactionError> {
    let reason = py_strip(reason);
    if reason.is_empty() {
        return Ok(refusal(
            "claim_hold_reason_required",
            "A hold needs a reason.",
        ));
    }
    let (caller, target) = match authorize(pool, caller, target).await? {
        Ok(authorized) => authorized,
        Err(refused) => return Ok(refused),
    };
    let lock = SessionVariableMutation { session_id: target };
    pool.transaction(Some(&lock), async |txn| {
        let now = Utc::now();
        if let Some(refused) = held_by_other(txn, caller, target, now).await? {
            return Ok(refused);
        }
        let marker = json!({HOLD: {
            "actor_session_id": caller,
            "reason": reason,
            "created_at": now.format(STAMP).to_string(),
        }});
        txn.execute(
            "INSERT INTO session_variables (session_id, variables, updated_at)
             VALUES ($1, $2, $3)
             ON CONFLICT (session_id) DO UPDATE
                SET variables = COALESCE(session_variables.variables, '{}'::jsonb)
                                || EXCLUDED.variables,
                    updated_at = EXCLUDED.updated_at",
            &[&target, &marker, &now],
        )
        .await?;
        Ok(json!({
            "success": true,
            "session_id": target,
            "actor_session_id": caller,
            "held_at": isoformat(&now),
            "expires_at": isoformat(&(now + HORIZON)),
        }))
    })
    .await
}

/// Releases the hold on a seat. Any authorized caller may clear one that is no longer live.
pub(crate) async fn release(
    pool: &Pool,
    caller: Option<&str>,
    target: &str,
) -> Result<Value, TransactionError> {
    let (caller, target) = match authorize(pool, caller, target).await? {
        Ok(authorized) => authorized,
        Err(refused) => return Ok(refused),
    };
    let lock = SessionVariableMutation { session_id: target };
    pool.transaction(Some(&lock), async |txn| {
        let now = Utc::now();
        if let Some(refused) = held_by_other(txn, caller, target, now).await? {
            return Ok(refused);
        }
        let released = txn
            .execute(
                "UPDATE session_variables SET variables = variables - $2::text, updated_at = $3
                 WHERE session_id = $1 AND jsonb_exists(variables, $2)",
                &[&target, &HOLD, &now],
            )
            .await?;
        Ok(json!({"success": true, "session_id": target, "released": released == 1}))
    })
    .await
}

async fn held_by_other(
    txn: &Transaction<'_>,
    caller: Uuid,
    target: Uuid,
    now: DateTime<Utc>,
) -> Result<Option<Value>, TransactionError> {
    let earliest = (now - HORIZON).format(STAMP).to_string();
    let latest = now.format(STAMP).to_string();
    let holder: Option<String> = txn
        .query_opt(LIVE_HOLDER, &[&target, &HOLD, &earliest, &latest])
        .await?
        .map(|row| row.get(0));
    Ok(holder
        .filter(|holder| *holder != caller.to_string())
        .map(|holder| {
            let mut refused = refusal(
                "claim_hold_held_by_other",
                "Only the session that placed this live hold may renew or release it.",
            );
            refused["actor_session_id"] = json!(holder);
            refused
        }))
}

/// The caller and target IDs, or the refusal for a caller that is no root terminal or a target
/// on another machine.
async fn authorize(
    pool: &Pool,
    caller: Option<&str>,
    reference: &str,
) -> Result<Result<(Uuid, Uuid), Value>, TransactionError> {
    pool.transaction(None, async |txn| {
        // Python resolves the caller without a project, so a bare `#N` names nobody.
        let caller = match caller {
            Some(caller) => load(txn, caller, None).await?,
            None => None,
        };
        let Some(caller) = caller.filter(|caller| {
            caller.session_type == "terminal"
                && caller.agent_run_id.is_none()
                && caller.agent_depth.unwrap_or_default() == 0
        }) else {
            return Ok(Err(refusal(
                "claim_hold_caller_forbidden",
                "Claim holds require a root interactive terminal caller.",
            )));
        };
        let Some(target) = load(txn, reference, Some(caller.project_id)).await? else {
            return Ok(Err(refusal(
                "claim_hold_target_not_found",
                format!("Session {reference} not found"),
            )));
        };
        if target.machine_id != caller.machine_id {
            let mut refused = refusal(
                "claim_hold_target_forbidden",
                "Claim holds are limited to sessions on the caller's machine.",
            );
            refused["target_session_id"] = json!(target.id);
            return Ok(Err(refused));
        }
        Ok(Ok((caller.id, target.id)))
    })
    .await
}

async fn load(
    txn: &Transaction<'_>,
    reference: &str,
    project_id: Option<Uuid>,
) -> Result<Option<SessionRow>, TransactionError> {
    match resolve_session_ref(txn, reference, project_id).await? {
        SessionReference::Found(id) => session_row(txn, id).await,
        _ => Ok(None),
    }
}
