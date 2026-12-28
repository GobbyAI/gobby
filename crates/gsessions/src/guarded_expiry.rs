//! The liveness monitor's guarded expiries, ported from Python's `expire_if_active` and
//! `expire_if_paused_terminal_exited` (`storage/sessions/_field_update.py:259-368`).

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::session_variables::{SessionVariableMutation, mutate_in};
use serde_json::json;
use uuid::Uuid;

use crate::events::StatusEffects;
use crate::model::{SessionRow, TERMINAL_OWNER_STATUSES};
use crate::mutate::{
    CONTESTED_TERMINAL_EXPIRY, StatusMutationError, StatusSink, dispatch_after_commit,
    status_transition,
};
use crate::store::session_row;

/// Expire a live session still as observed on `machine_id`. A session rebound or revived
/// since `observed_updated_at` is left alone.
pub async fn expire_if_active(
    pool: &Pool,
    session_id: Uuid,
    machine_id: Uuid,
    observed_updated_at: DateTime<Utc>,
    sink: &StatusSink,
) -> Result<Option<SessionRow>, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        let now = Utc::now();
        let changed = tx
            .query_opt(
                "UPDATE sessions s SET status = 'expired', updated_at = $1
                 WHERE s.id = $2 AND s.status = ANY($3) AND s.machine_id = $4 AND s.updated_at = $5
                   AND NOT EXISTS (
                       SELECT 1 FROM agent_runs r
                       WHERE r.id = s.agent_run_id AND r.status IN ('pending', 'running')
                   )
                 RETURNING s.id",
                &[
                    &now,
                    &session_id,
                    &&TERMINAL_OWNER_STATUSES[..],
                    &machine_id,
                    &observed_updated_at,
                ],
            )
            .await?;
        if changed.is_none() {
            return Ok(None);
        }
        expired(tx, session_id, now, sink.clone()).await
    })
    .await
    .map_err(DomainError::internal)
}

/// Expire an unchanged paused session bound to a confirmed exited native terminal. Only a
/// pane that exited under `live_host_epoch` proves a close; any other or unknown epoch
/// records the expiry as contested, in the same transaction.
pub async fn expire_if_paused_terminal_exited(
    pool: &Pool,
    session_id: Uuid,
    terminal_id: Uuid,
    machine_id: Uuid,
    observed_updated_at: DateTime<Utc>,
    live_host_epoch: Option<&str>,
    sink: &StatusSink,
) -> Result<Option<SessionRow>, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, StatusMutationError> {
        // The variable lock before the session row, the order every Rust variable writer
        // takes. Python takes them the other way round inside its marker writer.
        tx.acquire_lock(&SessionVariableMutation { session_id })
            .await?;
        let now = Utc::now();
        let terminal = terminal_id.to_string();
        let changed = tx
            .query_opt(
                "UPDATE sessions s SET status = 'expired', updated_at = $1
                 WHERE s.id = $2
                   AND s.status IN ('paused', 'waiting', 'idle')
                   AND s.machine_id = $3
                   AND s.updated_at = $4
                   AND s.terminal_context->>'gobby_terminal_id' = $5
                   AND NOT EXISTS (
                       SELECT 1 FROM agent_runs r
                       WHERE r.id = s.agent_run_id AND r.status IN ('pending', 'running')
                   )
                   AND EXISTS (
                       SELECT 1 FROM terminals t
                       WHERE t.id = $6
                         AND t.project_id = s.project_id
                         AND t.machine_id = s.machine_id
                         AND t.backend = 'native'
                         AND t.state = 'exited'
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM terminals live
                       WHERE live.session_id = s.id
                         AND live.state IN ('pending', 'live')
                   )
                 RETURNING (SELECT t.host_epoch FROM terminals t WHERE t.id = $6)",
                &[
                    &now,
                    &session_id,
                    &machine_id,
                    &observed_updated_at,
                    &terminal,
                    &terminal_id,
                ],
            )
            .await?;
        let Some(changed) = changed else {
            return Ok(None);
        };
        let exited: Option<String> = changed.try_get(0).map_err(DomainError::internal)?;
        // Only a pane that exited under the live host's epoch proves a close. An unknown
        // or empty live epoch, such as a restart before the host connects, may be a
        // drain, and so may an exited pane with no epoch.
        let proven = matches!(
            (live_host_epoch, exited.as_deref()),
            (Some(live), Some(exited)) if !live.is_empty() && live == exited
        );
        if !proven {
            let marker = json!({
                "cause": "terminal_drain",
                "created_at": now.format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string(),
            });
            mutate_in(
                tx,
                session_id,
                &[CONTESTED_TERMINAL_EXPIRY],
                false,
                |variables| {
                    variables.insert(CONTESTED_TERMINAL_EXPIRY.to_owned(), marker);
                    ((), true)
                },
            )
            .await
            .map_err(DomainError::internal)?;
        }
        Ok(expired(tx, session_id, now, sink.clone()).await?)
    })
    .await
    .map_err(|error| error.0)
}

/// The expired row, with `session_expired` and its transition dispatched after commit.
async fn expired(
    tx: &Transaction<'_>,
    session_id: Uuid,
    now: DateTime<Utc>,
    sink: StatusSink,
) -> Result<Option<SessionRow>, TransactionError> {
    let row = session_row(tx, session_id).await?;
    if let Some(row) = &row {
        let effects = StatusEffects {
            session_id,
            project_id: row.project_id,
            event: "session_expired",
            transition: Some(status_transition(row, "expired", now)),
        };
        dispatch_after_commit(tx, sink, effects);
    }
    Ok(row)
}
