//! Durable admission for replay. Each claim commits before the host is called.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_core::session_variables::{
    SessionVariableError, SessionVariableMutation, merge_variables_in,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::scheduler::Intent;

const REPLAY_STAMP: &str = "live_wake_replay_stamp";

#[derive(Deserialize, Serialize)]
struct ReplayStamp {
    turn_end: DateTime<Utc>,
    status: String,
    last_activity: DateTime<Utc>,
    mail_through: DateTime<Utc>,
}

impl ReplayStamp {
    fn same_parked_state(&self, other: &Self) -> bool {
        self.status == other.status && self.last_activity == other.last_activity
    }
}

pub(super) async fn recipients(
    pool: &Pool,
    machine: Uuid,
    include_web_chat: bool,
) -> Result<Vec<Uuid>, TransactionError> {
    pool.fenced_transaction(None, async |tx| {
        let rows = tx
            .query(
                "SELECT DISTINCT s.id FROM sessions s
                 JOIN inter_session_messages m ON m.to_session = s.id
                 WHERE s.machine_id = $1 AND ($2 OR s.session_type <> 'web_chat')
                   AND m.delivered_at IS NULL AND m.metadata_json ->> 'wake_requested' = 'true'
                 ORDER BY s.id",
                &[&machine, &include_web_chat],
            )
            .await?;
        rows.iter()
            .map(|row| row.try_get(0).map_err(TransactionError::from))
            .collect()
    })
    .await
}

/// Reserve under the variable lock used by committed status mutations. The shared successful
/// wake stamp stays independent of a reservation and is the only startup suppression proof.
pub(super) async fn reserve(
    pool: &Pool,
    machine: Uuid,
    session: Uuid,
    intent: &Intent,
    fence: &FenceCapture,
    include_web_chat: bool,
) -> Result<bool, SessionVariableError> {
    fence.with_current_binding(pool, || ())?;
    let status = match intent {
        Intent::Turn { status, .. } => Some(status.as_str()),
        _ => None,
    };
    let message = match intent {
        Intent::Notice { id, .. } => Some(*id),
        _ => None,
    };
    let lock = SessionVariableMutation {
        session_id: session,
    };
    pool.fenced_transaction(Some(&lock), async |tx| {
        let row = tx
            .query_opt(
                "SELECT s.updated_at, s.status, s.last_activity,
                        v.variables ->> 'live_wake_sent_at', v.variables -> $4::text,
                        wake.newest, wake.selected, s.session_type = 'web_chat'
                 FROM sessions s LEFT JOIN session_variables v ON v.session_id = s.id
                 CROSS JOIN LATERAL (
                     SELECT max(m.sent_at) AS newest,
                            max(m.sent_at) FILTER (WHERE m.id = $5::uuid) AS selected
                     FROM inter_session_messages m WHERE m.to_session = s.id
                       AND m.delivered_at IS NULL AND m.metadata_json ->> 'wake_requested' = 'true'
                 ) wake
                 WHERE s.id = $1 AND s.machine_id = $2 AND ($6 OR s.session_type <> 'web_chat')
                   AND ($3::text IS NULL OR s.status = $3)
                   AND wake.newest IS NOT NULL AND ($5::uuid IS NULL OR wake.selected IS NOT NULL)",
                &[
                    &session,
                    &machine,
                    &status,
                    &REPLAY_STAMP,
                    &message,
                    &include_web_chat,
                ],
            )
            .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let mut stamp = ReplayStamp {
            turn_end: match intent {
                Intent::Turn { at, .. } => *at,
                _ => row.try_get(0).map_err(TransactionError::from)?,
            },
            status: row.try_get(1).map_err(TransactionError::from)?,
            last_activity: row.try_get(2).map_err(TransactionError::from)?,
            mail_through: row.try_get(5).map_err(TransactionError::from)?,
        };
        let sent: Option<String> = row.try_get(3).map_err(TransactionError::from)?;
        let stored: Option<Value> = row.try_get(4).map_err(TransactionError::from)?;
        let previous = stored.and_then(|stamp| serde_json::from_value::<ReplayStamp>(stamp).ok());
        // A metadata edit can advance updated_at without ending another turn.
        if !matches!(intent, Intent::Turn { .. })
            && let Some(previous) = previous
                .as_ref()
                .filter(|previous| previous.same_parked_state(&stamp))
        {
            stamp.turn_end = previous.turn_end;
        }
        let selected: Option<DateTime<Utc>> = row.try_get(6).map_err(TransactionError::from)?;
        let boundary = match intent {
            Intent::Turn { .. } => stamp.turn_end,
            _ => selected.unwrap_or(stamp.turn_end.max(stamp.mail_through)),
        };
        // A web-chat dispatch stamp records queue acceptance. The unread query
        // above remains the authority on whether recovery still owes a wake.
        let web_chat: Option<bool> = row.try_get(7).map_err(TransactionError::from)?;
        let recheck_pending_chat = include_web_chat
            && web_chat == Some(true)
            && matches!(intent, Intent::Startup | Intent::Retry);
        let dispatched = sent
            .as_deref()
            .and_then(|sent| DateTime::parse_from_rfc3339(sent).ok())
            .is_some_and(|sent| sent.timestamp_micros() >= boundary.timestamp_micros());
        let reserved = previous.is_some_and(|previous| match intent {
            Intent::Startup | Intent::Retry => false,
            Intent::Notice { .. } => selected.is_some_and(|at| previous.mail_through >= at),
            Intent::Turn { .. } => {
                previous.turn_end.timestamp_micros() >= stamp.turn_end.timestamp_micros()
            }
        });
        if (dispatched && !recheck_pending_chat) || reserved {
            return Ok(false);
        }
        let updates = Map::from_iter([(REPLAY_STAMP.to_owned(), serde_json::to_value(stamp)?)]);
        merge_variables_in(tx, session, &updates).await?;
        // Local authority can be revoked during the write while the DB epoch is still current.
        fence.with_current_binding(pool, || ())?;
        Ok(true)
    })
    .await
}
