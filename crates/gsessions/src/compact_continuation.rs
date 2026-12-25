//! Storage for the one-shot handoff compact continuation marker.

use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use gobby_core::{
    postgres_pool::{Pool, Transaction, TransactionError},
    route_family::BoxFut,
};
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::{
    handoff_state::{PENDING, Variables, lock_variables, store_variables},
    hook_rows::HookMutationScope,
};

const MARKER: &str = "handoff_compact_continue_pending";
const NATIVE_RECEIVER: &str = "native_compact_receiver";
const MARKER_MAX_AGE: TimeDelta = TimeDelta::seconds(600);

/// Request-local proof from the admitted live CLI. The implementation verifies
/// the process's PID, birth identity, and OS tty against the locked stored row.
pub trait SameTerminal: Send + Sync {
    fn pid(&self) -> u32;

    fn verifies<'a>(&'a self, stored: &'a Value) -> BoxFut<'a, bool>;
}

pub struct TakenMarker {
    session_id: Uuid,
    source: Option<String>,
    external_id: Option<String>,
    pub payload: Value,
}

/// The confirmed attempt still owns the receiver's handoff wait. The
/// continuation marker may already be in the scheduler's custody.
pub async fn confirmed_compact_wait(
    tx: &Transaction<'_>,
    receiver: Uuid,
) -> Result<Option<(Uuid, String)>, TransactionError> {
    compact_receipt(tx, receiver, true).await
}

async fn compact_receipt(
    tx: &Transaction<'_>,
    receiver: Uuid,
    require_native_hold: bool,
) -> Result<Option<(Uuid, String)>, TransactionError> {
    let row = tx
        .query_opt(
            "SELECT h.session_id, d.attempt_id
             FROM session_handoff_deliveries d
             JOIN session_handoffs h ON h.id = d.handoff_id
             JOIN session_variables v ON v.session_id = h.session_id
             WHERE d.continuation_session_id = $1 AND d.boundary_kind = 'compact'
               AND v.variables -> $2 -> 'clear_session' = 'false'::jsonb
               AND v.variables -> $2 ->> 'handoff_record_id' = h.id::text
               AND v.variables -> $2 ->> 'attempt_id' = d.attempt_id
               AND v.variables -> $2 -> 'continuation_delivered' IS DISTINCT FROM 'true'::jsonb
               AND (NOT $4 OR v.variables -> $2 ->> $5 = d.continuation_session_id::text)
               AND (v.variables -> $3 IS NULL
                    OR v.variables -> $3 ->> 'attempt_id' = d.attempt_id)",
            &[
                &receiver,
                &PENDING,
                &MARKER,
                &require_native_hold,
                &NATIVE_RECEIVER,
            ],
        )
        .await?;
    row.map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .transpose()
}

/// Arm only the attempt this native hook can associate with the verified seat.
/// Existing worker-owned compact markers do not carry this native claim.
pub async fn arm_native_compact_wait(
    pool: &Pool,
    hook_session: Uuid,
    receiver: Uuid,
) -> Result<bool, TransactionError> {
    pool.transaction(None, async |tx| {
        let receipt = compact_receipt(tx, receiver, false).await?;
        let (origin, expected) = if let Some(receipt) = receipt {
            receipt
        } else {
            let sessions = [hook_session, receiver];
            let candidates = tx
                .query(
                    "SELECT session_id, variables -> $2 ->> 'attempt_id' FROM session_variables
                     WHERE session_id = ANY($1) AND variables -> $2 -> 'clear_session' = 'false'
                       AND variables -> $2 ->> 'attempt_id' <> ''
                       AND variables -> $2 -> 'continuation_delivered' IS DISTINCT FROM 'true'::jsonb",
                    &[&sessions.as_slice(), &PENDING],
                )
                .await?;
            let [origin] = candidates.as_slice() else {
                return Ok(false);
            };
            (origin.try_get(0)?, origin.try_get(1)?)
        };
        let updated = tx
            .execute(
                "UPDATE session_variables
                 SET variables = jsonb_set(variables, ARRAY[$2, $3], to_jsonb($4::text)),
                     updated_at = CURRENT_TIMESTAMP
                 WHERE session_id = $1 AND variables -> $2 -> 'clear_session' = 'false'
                   AND variables -> $2 ->> 'attempt_id' = $5
                   AND variables -> $2 -> 'continuation_delivered' IS DISTINCT FROM 'true'::jsonb
                   AND (variables -> $2 ->> $3 IS NULL OR variables -> $2 ->> $3 = $4)",
                &[&origin, &PENDING, &NATIVE_RECEIVER, &receiver.to_string(), &expected],
            )
            .await?;
        Ok(updated == 1)
    })
    .await
}

/// Release the lifecycle hold without consuming the handoff the prompt pulls.
pub async fn complete_compact_continuation(
    pool: &Pool,
    receiver: Uuid,
    attempt: &str,
) -> Result<(), TransactionError> {
    pool.transaction(None, async |tx| {
        if let Some((origin, current)) = confirmed_compact_wait(tx, receiver).await?
            && current == attempt
        {
            tx.execute(
                "UPDATE session_variables
                 SET variables = jsonb_set(variables, ARRAY[$2, 'continuation_delivered'], 'true'),
                     updated_at = CURRENT_TIMESTAMP
                 WHERE session_id = $1 AND variables -> $2 ->> 'attempt_id' = $3
                   AND variables -> $2 ->> $4 = $5",
                &[
                    &origin,
                    &PENDING,
                    &attempt,
                    &NATIVE_RECEIVER,
                    &receiver.to_string(),
                ],
            )
            .await?;
        }
        Ok(())
    })
    .await
}

/// The hook came from the bound row, a verified alias for the terminal owner,
/// or a row which could not prove its claim to a differently bound seat.
pub enum CompactSeat {
    Bound,
    VerifiedOwner { session: Uuid, external: String },
    Refused,
}

pub async fn resolve_compact_seat(
    pool: &Pool,
    scope: HookMutationScope,
    hook_session: Uuid,
    (source, external): (&str, &str),
    proof: Option<&dyn SameTerminal>,
) -> Result<CompactSeat, TransactionError> {
    pool.read_snapshot(async |tx| {
        let owner = tx
            .query_opt(
                "SELECT h.terminal_context, s.id, s.external_id, s.terminal_context,
                    (t.backend = 'native' AND t.ownership = 'gobby' AND t.state = 'live'
                     AND t.machine_id = $2 AND t.project_id = $3
                     AND s.machine_id = $2 AND s.project_id = $3 AND s.source = h.source
                     AND s.session_type = 'terminal' AND s.status NOT IN ('deleted', 'expired')
                     AND s.terminal_context ->> 'gobby_terminal_id' = t.id::text) IS TRUE
                 FROM sessions h
                 JOIN terminals t ON t.id::text = h.terminal_context ->> 'gobby_terminal_id'
                 JOIN sessions s ON s.id = t.session_id
                 WHERE h.id = $1 AND h.machine_id = $2 AND h.project_id = $3
                   AND h.source = $4 AND h.external_id = $5 AND h.session_type = 'terminal'
                   AND s.id <> h.id",
                &[
                    &hook_session,
                    &scope.machine_id,
                    &scope.project_id,
                    &source,
                    &external,
                ],
            )
            .await?;
        let Some(owner) = owner else {
            return Ok(CompactSeat::Bound);
        };
        let Some(proof) = proof else {
            return Ok(CompactSeat::Refused);
        };
        let hook_context: Option<Value> = owner.try_get(0)?;
        let owner_context: Option<Value> = owner.try_get(3)?;
        if !owner.try_get::<_, bool>(4)?
            || !verified_context(proof, hook_context.as_ref()).await
            || !verified_context(proof, owner_context.as_ref()).await
        {
            return Ok(CompactSeat::Refused);
        }
        let session = owner.try_get(1)?;
        Ok(CompactSeat::VerifiedOwner {
            session,
            external: owner.try_get(2)?,
        })
    })
    .await
}

async fn verified_context(proof: &dyn SameTerminal, context: Option<&Value>) -> bool {
    match context {
        Some(context) => proof.verifies(context).await,
        None => false,
    }
}

pub async fn take_marker(
    pool: &Pool,
    scope: HookMutationScope,
    session_id: Uuid,
    source: &str,
    external_id: &str,
    proof: Option<&dyn SameTerminal>,
    now: DateTime<Utc>,
) -> Result<Option<TakenMarker>, TransactionError> {
    take_marker_matching(
        pool,
        scope,
        session_id,
        (source, external_id),
        proof,
        now,
        None,
    )
    .await
}

/// Take only the continuation marker associated with a verified compact receipt.
pub async fn take_marker_for_attempt(
    pool: &Pool,
    scope: HookMutationScope,
    session_id: Uuid,
    identity: (&str, &str),
    proof: Option<&dyn SameTerminal>,
    now: DateTime<Utc>,
    attempt_id: &str,
) -> Result<Option<TakenMarker>, TransactionError> {
    take_marker_matching(
        pool,
        scope,
        session_id,
        identity,
        proof,
        now,
        Some(attempt_id),
    )
    .await
}

async fn take_marker_matching(
    pool: &Pool,
    scope: HookMutationScope,
    session_id: Uuid,
    (source, external_id): (&str, &str),
    proof: Option<&dyn SameTerminal>,
    now: DateTime<Utc>,
    attempt_id: Option<&str>,
) -> Result<Option<TakenMarker>, TransactionError> {
    let pid = proof.map(|proof| proof.pid().to_string());
    let matches_attempt = |marker: Option<&Value>| {
        attempt_id.is_none_or(|expected| crate::handoff_state::names_attempt(marker, expected))
    };
    pool.transaction(None, async |tx| {
        // Lock sessions in a common order before locking their variables. The
        // PID narrows the scan. The live proof must still verify locked context.
        let rows = tx
            .query(
                "SELECT id, terminal_context, source, external_id FROM sessions
                  WHERE machine_id = $1 AND project_id = $2
                    AND session_type = 'terminal'
                    AND ((id = $3 AND source = $4 AND external_id = $5
                            AND status NOT IN ('deleted', 'expired'))
                         OR (id <> $3 AND terminal_context ->> 'parent_pid' = $6
                            AND status <> 'deleted'))
                  ORDER BY id FOR UPDATE",
                &[
                    &scope.machine_id,
                    &scope.project_id,
                    &session_id,
                    &source,
                    &external_id,
                    &pid,
                ],
            )
            .await?;
        let Some(target) = rows.iter().find(|row| row.get::<_, Uuid>(0) == session_id) else {
            return Ok(None);
        };
        if let Some(variables) = lock_variables(tx, session_id).await? {
            let marker = variables.get(MARKER);
            if marker.is_some() && !matches_attempt(marker) {
                return Ok(None);
            }
            if let Some(marker) = take_locked(tx, target, variables).await?
                && fresh(&marker.payload, now)
            {
                return Ok(Some(marker));
            }
        }
        let Some(proof) = proof else {
            return Ok(None);
        };
        if !verified_context(proof, target.get::<_, Option<Value>>(1).as_ref()).await {
            return Ok(None);
        }

        let mut source = None;
        for row in &rows {
            let sibling_id: Uuid = row.get(0);
            if sibling_id == session_id {
                continue;
            }
            let Some(variables) = lock_variables(tx, sibling_id).await? else {
                continue;
            };
            if !variables.get(MARKER).is_some_and(Value::is_object)
                || !matches_attempt(variables.get(MARKER))
            {
                continue;
            }
            if verified_context(proof, row.get::<_, Option<Value>>(1).as_ref()).await {
                if source.is_some() {
                    return Ok(None);
                }
                source = Some((row, variables));
            }
        }
        match source {
            Some((row, variables)) => Ok(take_locked(tx, row, variables)
                .await?
                .filter(|marker| fresh(&marker.payload, now))),
            None => Ok(None),
        }
    })
    .await
}

async fn take_locked(
    tx: &Transaction<'_>,
    row: &Row,
    mut variables: Variables,
) -> Result<Option<TakenMarker>, TransactionError> {
    let Some(payload) = variables.remove(MARKER) else {
        return Ok(None);
    };
    let session_id = row.get("id");
    store_variables(tx, session_id, variables).await?;
    Ok(Some(TakenMarker {
        session_id,
        source: row.get("source"),
        external_id: row.get("external_id"),
        payload,
    }))
}

fn fresh(payload: &Value, now: DateTime<Utc>) -> bool {
    let Some(created_at) = payload.get("created_at").and_then(Value::as_str) else {
        return false;
    };
    let parsed = DateTime::parse_from_rfc3339(created_at)
        .map(|value| value.with_timezone(&Utc))
        .or_else(|_| {
            // Python interprets an offset-free marker timestamp as UTC.
            NaiveDateTime::parse_from_str(created_at, "%Y-%m-%dT%H:%M:%S%.f")
                .or_else(|_| NaiveDateTime::parse_from_str(created_at, "%Y-%m-%d %H:%M:%S%.f"))
                .map(|value| value.and_utc())
        });
    parsed.is_ok_and(|created_at| {
        let age = now.signed_duration_since(created_at);
        (TimeDelta::zero()..=MARKER_MAX_AGE).contains(&age)
    })
}

pub async fn restore_marker(
    pool: &Pool,
    scope: HookMutationScope,
    marker: &TakenMarker,
) -> Result<(), TransactionError> {
    pool.transaction(None, async |tx| {
        let source = tx
            .query_opt(
                "SELECT 1 FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3
                    AND source IS NOT DISTINCT FROM $4 AND external_id IS NOT DISTINCT FROM $5
                    AND session_type = 'terminal' AND status <> 'deleted' FOR UPDATE",
                &[&marker.session_id, &scope.machine_id, &scope.project_id, &marker.source, &marker.external_id],
            )
            .await?;
        if source.is_some() {
            tx.execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)
                 ON CONFLICT (session_id) DO UPDATE
                    SET variables = CASE
                          WHEN jsonb_typeof(session_variables.variables) = 'object'
                            THEN session_variables.variables || EXCLUDED.variables
                          ELSE EXCLUDED.variables
                        END,
                        updated_at = CURRENT_TIMESTAMP
                  WHERE NOT COALESCE(
                    jsonb_typeof(session_variables.variables) = 'object'
                      AND jsonb_exists(session_variables.variables, $3), false)",
                &[
                    &marker.session_id,
                    &json!({(MARKER): &marker.payload}),
                    &MARKER,
                ],
            )
            .await?;
        } else {
            tracing::warn!(session_id = %marker.session_id, "compact continuation marker source no longer matches its locked identity");
        }
        Ok(())
    })
    .await
}
