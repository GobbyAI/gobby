//! The durable admission decision for a replay. The dispatcher runs after the claim commits.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_variables::{
    SessionVariableError, SessionVariableMutation, merge_variables_in,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

const REPLAY_STAMP: &str = "live_wake_replay_stamp";

#[derive(Deserialize, Serialize)]
struct ReplayStamp {
    turn_end: DateTime<Utc>,
    status: String,
    last_activity: DateTime<Utc>,
    mail_through: DateTime<Utc>,
}

pub(super) async fn recipients(pool: &Pool, machine: Uuid) -> Result<Vec<Uuid>, TransactionError> {
    pool.fenced_transaction(None, async |tx| {
        let rows = tx
            .query(
                "SELECT DISTINCT s.id FROM sessions s
                 JOIN inter_session_messages m ON m.to_session = s.id
                 WHERE s.machine_id = $1 AND s.session_type <> 'web_chat'
                   AND m.delivered_at IS NULL AND m.metadata_json ->> 'wake_requested' = 'true'
                 ORDER BY s.id",
                &[&machine],
            )
            .await?;
        Ok(rows.iter().map(|row| row.get(0)).collect())
    })
    .await
}

/// Reserve the current durable turn under the same variable lock used for status changes.
/// The shared success stamp covers a wake already delivered by either host. The reservation
/// covers repetition after a refusal or interrupted send without consuming any mailbox row.
pub(super) async fn reserve(
    pool: &Pool,
    machine: Uuid,
    session: Uuid,
    transition: Option<(&str, DateTime<Utc>)>,
    message: Option<Uuid>,
) -> Result<bool, SessionVariableError> {
    let status = transition.map(|(status, _)| status);
    let lock = SessionVariableMutation {
        session_id: session,
    };
    pool.fenced_transaction(Some(&lock), async |tx| {
        let row = tx
            .query_opt(
                "SELECT s.updated_at, s.status, s.last_activity,
                        v.variables ->> 'live_wake_sent_at', v.variables -> $4::text,
                        wake.newest, wake.selected
                 FROM sessions s LEFT JOIN session_variables v ON v.session_id = s.id
                 CROSS JOIN LATERAL (
                     SELECT max(m.sent_at) AS newest,
                            max(m.sent_at) FILTER (WHERE m.id = $5::uuid) AS selected
                     FROM inter_session_messages m WHERE m.to_session = s.id
                       AND m.delivered_at IS NULL AND m.metadata_json ->> 'wake_requested' = 'true'
                 ) wake
                 WHERE s.id = $1 AND s.machine_id = $2 AND s.session_type <> 'web_chat'
                   AND ($3::text IS NULL OR s.status = $3)
                   AND wake.newest IS NOT NULL AND ($5::uuid IS NULL OR wake.selected IS NOT NULL)",
                &[&session, &machine, &status, &REPLAY_STAMP, &message],
            )
            .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let stamp = ReplayStamp {
            turn_end: transition.map_or_else(|| row.get(0), |(_, at)| at),
            status: row.get(1),
            last_activity: row.get(2),
            mail_through: row.get(5),
        };
        let sent: Option<String> = row.get(3);
        let reserved: Option<Value> = row.get(4);
        let selected: Option<DateTime<Utc>> = row.get(6);
        let delivered = sent
            .as_deref()
            .and_then(|sent| DateTime::parse_from_rfc3339(sent).ok())
            .is_some_and(|sent| {
                sent.timestamp_micros() >= selected.unwrap_or(stamp.turn_end).timestamp_micros()
            });
        let reserved = reserved
            .and_then(|stored| serde_json::from_value::<ReplayStamp>(stored).ok())
            .is_some_and(|previous| match selected {
                // A new notice is a new request, even after an earlier attempt in this turn.
                Some(selected) => previous.mail_through >= selected,
                None => {
                    previous.turn_end.timestamp_micros() >= stamp.turn_end.timestamp_micros()
                    // At startup no transition effect is available. An edit to a parked row
                    // with the same status and activity does not by itself establish a new turn.
                        || (transition.is_none()
                            && previous.status == stamp.status
                            && previous.last_activity == stamp.last_activity)
                }
            });
        if delivered || reserved {
            return Ok(false);
        }
        let updates = Map::from_iter([(REPLAY_STAMP.to_owned(), serde_json::to_value(stamp)?)]);
        merge_variables_in(tx, session, &updates).await?;
        Ok(true)
    })
    .await
}
