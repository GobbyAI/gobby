//! Wake state from the hub rows: status, route, unread mail, debounce and handoff markers,
//! at parity with Python's `_dispatch_live_wake` inputs (events/wake.py:531-671).

use chrono::{DateTime, TimeDelta, Utc};
use gobby_agents::host::{WakeRoute, WakeState};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_terminals::repository::{self, RepositoryError, State, Terminal, session_binding};
use serde_json::Value;
use uuid::Uuid;

use super::TARGET;

/// `LIVE_WAKE_FRESH_SECONDS` (wake.py:77).
const FRESH: TimeDelta = TimeDelta::seconds(30);

/// The session row, its unread mail and the three wake variables, in one read.
const SELECT_SESSION: &str = "SELECT s.status, s.agent_depth, s.session_type, \
     EXISTS (SELECT 1 FROM inter_session_messages m \
             WHERE m.to_session = s.id AND m.delivered_at IS NULL), \
     (v.variables -> 'live_wake_sent_at')::text, \
     (v.variables -> '_handoff_turn_end_pending')::text, \
     (v.variables -> 'set_handoff_pending')::text, \
     s.source, s.updated_at, s.last_activity, s.agent_run_id \
     FROM sessions s LEFT JOIN session_variables v ON v.session_id = s.id \
     WHERE s.id = $1";

/// `has_read_since` (inter_session_messages.py:306-315).
const SELECT_READ_SINCE: &str = "SELECT EXISTS (SELECT 1 FROM inter_session_messages \
     WHERE to_session = $1 AND delivered_at > $2::text::timestamptz)";

/// `delivered_compact_continuation`'s receipt (compact_continuation_store.py:172-193).
const SELECT_RECEIPT: &str = "SELECT 1 FROM session_handoff_deliveries \
     WHERE handoff_id = $1 AND attempt_id = $2 AND boundary_kind = 'compact' \
     AND continuation_session_id = $3";

struct Session {
    id: Uuid,
    status: String,
    agent_depth: i32,
    session_type: String,
    unread: bool,
    sent_at: Option<Value>,
    turn_end_pending: Option<Value>,
    handoff_marker: Option<Value>,
    source: String,
    updated_at: DateTime<Utc>,
    last_activity: DateTime<Utc>,
    agent_run_id: Option<Uuid>,
}

/// What a reconcile reads of a session: its row's clocks, and the local terminal it is
/// probed through, if any.
pub(super) struct Facts {
    pub(super) id: Uuid,
    pub(super) status: String,
    pub(super) session_type: String,
    pub(super) source: String,
    pub(super) updated_at: DateTime<Utc>,
    pub(super) last_activity: DateTime<Utc>,
    pub(super) terminal: Option<Uuid>,
}

pub(super) async fn facts(
    pool: &Pool,
    machine_id: Uuid,
    id: Uuid,
) -> Result<Option<Facts>, RepositoryError> {
    pool.read_snapshot(async |tx| {
        let Some(session) = session(tx, id).await? else {
            return Ok(None);
        };
        let terminal = match route(tx, machine_id, &session).await?.0 {
            WakeRoute::LocalTerminal(terminal) => terminal.parse().ok(),
            _ => None,
        };
        Ok(Some(Facts {
            id,
            status: session.status,
            session_type: session.session_type,
            source: session.source,
            updated_at: session.updated_at,
            last_activity: session.last_activity,
            terminal,
        }))
    })
    .await
}

pub(super) async fn wake_state(
    pool: &Pool,
    machine_id: Uuid,
    session: Uuid,
) -> Result<Option<WakeState>, DomainError> {
    pool.transaction(None, async |tx| read(tx, machine_id, session).await)
        .await
        .map_err(|error: RepositoryError| {
            tracing::error!(target: TARGET, %session, %error, "wake state read failed");
            DomainError::internal(error)
        })
}

async fn read(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    id: Uuid,
) -> Result<Option<WakeState>, RepositoryError> {
    let Some(session) = session(tx, id).await? else {
        return Ok(None);
    };
    let debounced = debounced(tx, &session).await?;
    let handoff_attempt = handoff_attempt(tx, &session).await?;
    let (route, spawned_run_id) = route(tx, machine_id, &session).await?;
    let handoff_pending = session.turn_end_pending == Some(Value::Bool(true))
        && session
            .handoff_marker
            .as_ref()
            .is_some_and(Value::is_object);
    Ok(Some(WakeState {
        status: session.status,
        route,
        spawned_run_id,
        unread: session.unread,
        debounced,
        handoff_pending,
        handoff_attempt,
    }))
}

async fn session(tx: &Transaction<'_>, id: Uuid) -> Result<Option<Session>, RepositoryError> {
    let Some(row) = tx.query_opt(SELECT_SESSION, &[&id]).await? else {
        return Ok(None);
    };
    let json = |index: usize| -> Result<Option<Value>, RepositoryError> {
        let text: Option<String> = row.try_get(index).map_err(TransactionError::from)?;
        Ok(text.as_deref().map(serde_json::from_str).transpose()?)
    };
    let status: Option<String> = row.try_get(0).map_err(TransactionError::from)?;
    let agent_depth: Option<i32> = row.try_get(1).map_err(TransactionError::from)?;
    Ok(Some(Session {
        id,
        status: status.unwrap_or_default(),
        agent_depth: agent_depth.unwrap_or(0),
        session_type: row.try_get(2).map_err(TransactionError::from)?,
        unread: row.try_get(3).map_err(TransactionError::from)?,
        sent_at: json(4)?,
        turn_end_pending: json(5)?,
        handoff_marker: json(6)?,
        source: row.try_get(7).map_err(TransactionError::from)?,
        updated_at: row.try_get(8).map_err(TransactionError::from)?,
        last_activity: row.try_get(9).map_err(TransactionError::from)?,
        agent_run_id: row.try_get(10).map_err(TransactionError::from)?,
    }))
}

/// `_should_send_live_wake` negated (wake.py:954-977): a fresh stamp holds until a read after
/// it, a stale one only while no mail is undelivered. A missing or unparsable stamp holds nothing.
async fn debounced(tx: &Transaction<'_>, session: &Session) -> Result<bool, RepositoryError> {
    let Some(cutoff) = session
        .sent_at
        .as_ref()
        .and_then(Value::as_str)
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|at| at.with_timezone(&Utc))
    else {
        return Ok(false);
    };
    if Utc::now() - cutoff >= FRESH {
        return Ok(!session.unread);
    }
    let cutoff = cutoff.to_rfc3339();
    let row = tx
        .query_one(SELECT_READ_SINCE, &[&session.id, &cutoff])
        .await?;
    let read_since: bool = row.try_get(0).map_err(TransactionError::from)?;
    Ok(!read_since)
}

/// `delivered_compact_continuation`, read only for an awaiting_handoff session outside web chat
/// (wake.py:609-612).
async fn handoff_attempt(
    tx: &Transaction<'_>,
    session: &Session,
) -> Result<Option<String>, RepositoryError> {
    if session.status != "awaiting_handoff" || session.session_type == "web_chat" {
        return Ok(None);
    }
    let Some(marker) = session.handoff_marker.as_ref().and_then(Value::as_object) else {
        return Ok(None);
    };
    if marker.get("clear_session") != Some(&Value::Bool(false)) {
        return Ok(None);
    }
    let attempt = marker
        .get("attempt_id")
        .and_then(Value::as_str)
        .filter(|attempt| !attempt.is_empty());
    let handoff = marker
        .get("handoff_record_id")
        .and_then(Value::as_str)
        .and_then(|handoff| handoff.parse::<Uuid>().ok());
    let (Some(attempt), Some(handoff)) = (attempt, handoff) else {
        return Ok(None);
    };
    let receipt = tx
        .query_opt(SELECT_RECEIPT, &[&handoff, &attempt, &session.id])
        .await?;
    Ok(receipt.map(|_| attempt.to_owned()))
}

/// Web chat, then the managed terminal, then SDK for a sub-agent (wake.py:618-671).
async fn route(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    session: &Session,
) -> Result<(WakeRoute, Option<Uuid>), RepositoryError> {
    if session.session_type == "web_chat" {
        return Ok((WakeRoute::WebChat, None));
    }
    if let Some(terminal) = managed_terminal(tx, session).await? {
        if terminal.machine_id != machine_id {
            return Ok((
                WakeRoute::NodeTerminal {
                    id: terminal.id.to_string(),
                    machine_id: terminal.machine_id.to_string(),
                },
                None,
            ));
        }
        let mut spawned_run_id = None;
        if let Some(run_id) = session.agent_run_id
            && terminal.state == State::Live
            && terminal.session_id == Some(session.id)
            && terminal.agent_run_id == Some(run_id)
            && tx
                .query_opt(
                    "SELECT 1 FROM agent_runs WHERE id = $1 AND child_session_id = $2
                     AND terminal_id = $3 AND machine_id = $4 AND status = 'running'",
                    &[&run_id, &session.id, &terminal.id, &machine_id],
                )
                .await?
                .is_some()
        {
            spawned_run_id = Some(run_id);
        }
        return Ok((
            WakeRoute::LocalTerminal(terminal.id.to_string()),
            spawned_run_id,
        ));
    }
    let route = if session.agent_depth == 0 {
        WakeRoute::Unavailable
    } else {
        WakeRoute::Sdk
    };
    Ok((route, None))
}

/// The pending or live row bound to the session. Python's `resolve_live_for_session`
/// (storage/terminals.py:430-454) falls back to a row the stored terminal context names; native
/// does not, because that id is no proof the session runs there. The next attested hook binds
/// the pane it proves. The route only names the target: the terminal host proves write
/// authority under its lock before any input.
async fn managed_terminal(
    tx: &Transaction<'_>,
    session: &Session,
) -> Result<Option<Terminal>, RepositoryError> {
    let Some(id) = session_binding::live_for_session(tx, session.id).await? else {
        return Ok(None);
    };
    repository::get(tx, id).await
}
