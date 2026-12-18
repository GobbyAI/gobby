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
    handoff_state::{Variables, lock_variables, store_variables},
    hook_rows::HookMutationScope,
};

const MARKER: &str = "handoff_compact_continue_pending";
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
        let (Some(proof), Some(target_context)) = (proof, target.get::<_, Option<Value>>(1)) else {
            return Ok(None);
        };
        if !proof.verifies(&target_context).await {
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
            let Some(context) = row.get::<_, Option<Value>>(1) else {
                continue;
            };
            if proof.verifies(&context).await {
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
