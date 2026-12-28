//! The session expiry steps that this family owns, ported from Python's
//! `storage/session_lifecycle.py`.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::Value;
use tokio_postgres::Row;
use uuid::Uuid;

use crate::claim_hold::delete_expired_variables;
use crate::events::{StatusEffects, StatusTransition};
use crate::expiry::{HandoffCandidate, ReleasedTerminals};
use crate::model::session_ref_text;
use crate::mutate::{StatusSink, dispatch_after_commit};
use crate::recorded_process::{recorded_process_runs, same_process};
use crate::register::LIVE_STATUSES;
use crate::variables::HAS_UNCLAIMED_EDITS;

/// One owned step of the hourly expiry pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpiryStep {
    IdleInactive,
    OrphanedHandoffs,
    ExpiredVariables,
    StaleSessions,
    EmptySessions,
    PruneEmpty,
}

impl ExpiryStep {
    /// Every owned step, in the order the pass runs them.
    pub const ALL: [Self; 6] = [
        Self::IdleInactive,
        Self::OrphanedHandoffs,
        Self::ExpiredVariables,
        Self::StaleSessions,
        Self::EmptySessions,
        Self::PruneEmpty,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::IdleInactive => "idle-inactive-sessions",
            Self::OrphanedHandoffs => "expire-orphaned-handoffs",
            // Python's `expired-session-state` also settles pending interactions, so it keeps
            // that name.
            Self::ExpiredVariables => "expired-session-variables",
            Self::StaleSessions => "expire-stale-sessions",
            Self::EmptySessions => "expire-empty-sessions",
            Self::PruneEmpty => "prune-empty-sessions",
        }
    }

    /// Whether the step expires sessions, so each one gets its own transaction.
    pub const fn expires_sessions(self) -> bool {
        matches!(
            self,
            Self::OrphanedHandoffs | Self::StaleSessions | Self::EmptySessions
        )
    }
}

/// The one session a transaction of an expiring step may change.
#[derive(Clone, Copy, Debug)]
pub struct DueSession<'a> {
    pub id: Uuid,
    /// Every session [`due_sessions`] selected with it.
    pub selected: &'a [Uuid],
}

/// The configured thresholds, and the machine whose processes this daemon can see.
#[derive(Clone, Copy, Debug)]
pub struct ExpirySettings {
    pub idle_minutes: f64,
    pub stale_hours: f64,
    pub machine_id: Option<Uuid>,
}

/// What a status effect needs of a changed row. A pruned row is gone afterwards.
pub(crate) const CHANGED: &str =
    "RETURNING id, project_id, agent_run_id, seq_num, source, updated_at,
    (SELECT name FROM projects WHERE projects.id = sessions.project_id)";

/// A handoff nobody picked up for half an hour.
const WAITING: &str = "status = 'awaiting_handoff' AND source <> 'system'
    AND updated_at < NOW() - INTERVAL '30 minutes'";

/// A live session with no activity for `$2` hours. `$1` is [`LIVE_STATUSES`].
const STALE: &str = "status = ANY($1) AND source <> 'system'
    AND last_activity < NOW() - ($2::float8 * INTERVAL '1 hour')";

/// A live session without messages or activity for two hours. `$1` is [`LIVE_STATUSES`].
const EMPTY: &str = "status = ANY($1) AND source <> 'system' AND COALESCE(message_count, 0) = 0
    AND last_activity < NOW() - INTERVAL '2 hours'";

/// The sessions an expiring step may be due to expire, read without locks. Each one's own
/// transaction decides, with the step's whole condition.
pub async fn due_sessions(
    tx: &Transaction<'_>,
    step: ExpiryStep,
    settings: &ExpirySettings,
) -> Result<Vec<Uuid>, TransactionError> {
    let select = |due: &str| format!("SELECT id FROM sessions WHERE {due} ORDER BY id");
    let live = LIVE_STATUSES.as_slice();
    let rows = match step {
        ExpiryStep::OrphanedHandoffs => tx.query(&select(WAITING), &[]).await?,
        ExpiryStep::StaleSessions => {
            tx.query(&select(STALE), &[&live, &settings.stale_hours])
                .await?
        }
        ExpiryStep::EmptySessions => tx.query(&select(EMPTY), &[&live]).await?,
        ExpiryStep::IdleInactive | ExpiryStep::ExpiredVariables | ExpiryStep::PruneEmpty => {
            Vec::new()
        }
    };
    rows.iter().map(|row| Ok(row.try_get(0)?)).collect()
}

/// Runs one step in the caller's transaction and returns how many rows it changed. An expiring
/// step changes only `due` when given. Each session's effects go to `sink` after the commit.
pub async fn run_expiry_step(
    tx: &Transaction<'_>,
    step: ExpiryStep,
    due: Option<DueSession<'_>>,
    settings: &ExpirySettings,
    terminals: &dyn ReleasedTerminals,
    sink: &StatusSink,
) -> Result<u64, TransactionError> {
    let now = Utc::now();
    let (rows, status, event, at) = match step {
        ExpiryStep::IdleInactive => (
            idle_inactive(tx, settings.idle_minutes).await?,
            "idle",
            "",
            Some(now),
        ),
        ExpiryStep::OrphanedHandoffs => (
            expire_orphaned_handoffs(tx, terminals, settings, due).await?,
            "expired",
            "",
            None,
        ),
        ExpiryStep::ExpiredVariables => return delete_expired_variables(tx, now).await,
        ExpiryStep::StaleSessions => (expire_stale(tx, settings, due).await?, "expired", "", None),
        ExpiryStep::EmptySessions => (expire_empty(tx, due).await?, "expired", "", None),
        ExpiryStep::PruneEmpty => (
            prune_empty(tx).await?,
            "deleted",
            "session_deleted",
            Some(now),
        ),
    };
    for row in &rows {
        let effects = effects(row, status, event, at)?;
        dispatch_after_commit(tx, sink.clone(), effects);
    }
    Ok(rows.len() as u64)
}

/// The effects of one changed row. Without its own time a transition takes the row's clock.
pub(crate) fn effects(
    row: &Row,
    status: &str,
    event: &'static str,
    at: Option<DateTime<Utc>>,
) -> Result<StatusEffects, TransactionError> {
    let session_id = row.try_get(0)?;
    let project_id = row.try_get(1)?;
    let seq_num = row.try_get(3)?;
    let transitioned_at = match at {
        Some(at) => at,
        None => row.try_get(5)?,
    };
    let project_name: Option<&str> = row.try_get(6)?;
    Ok(StatusEffects {
        session_id,
        project_id,
        event,
        transition: Some(StatusTransition {
            session_id,
            project_id,
            agent_run_id: row.try_get(2)?,
            status: status.to_owned(),
            transitioned_at,
            seq_num,
            source: row.try_get(4)?,
            pulse_fence: None,
            session_ref: Some(session_ref_text(
                session_id,
                project_id,
                project_name,
                seq_num,
            )),
        }),
    })
}

/// Leaves `updated_at` alone, so later steps still see when the session last changed.
async fn idle_inactive(tx: &Transaction<'_>, minutes: f64) -> Result<Vec<Row>, TransactionError> {
    tx.query(
        &format!(
            "UPDATE sessions SET status = 'idle'
             WHERE status = 'active' AND source <> 'system'
               AND last_activity < NOW() - ($1::float8 * INTERVAL '1 minute')
             {CHANGED}"
        ),
        &[&minutes],
    )
    .await
}

/// Expires waiting sessions that name no tracked terminal, and those whose terminal its
/// owner released. A terminal session without a terminal still waits while its recorded CLI
/// runs: a CLI outside every tracked pane, such as a background session, names none.
async fn expire_orphaned_handoffs(
    tx: &Transaction<'_>,
    terminals: &dyn ReleasedTerminals,
    settings: &ExpirySettings,
    due: Option<DueSession<'_>>,
) -> Result<Vec<Row>, TransactionError> {
    let only = due.map(|due| due.id);
    // The lock keeps each candidate as it was until the update below.
    let rows = tx
        .query(
            &format!(
                "SELECT id, terminal_context ->> 'gobby_terminal_id', project_id, machine_id
                 FROM sessions
                 WHERE {WAITING} AND session_type = 'terminal'
                   AND NULLIF(terminal_context ->> 'gobby_terminal_id', '') IS NOT NULL
                   AND ($1::uuid IS NULL OR id = $1)
                 ORDER BY id FOR UPDATE"
            ),
            &[&only],
        )
        .await?;
    let candidates = rows
        .iter()
        .map(|row| {
            Ok(HandoffCandidate {
                session_id: row.try_get(0)?,
                terminal_id: row.try_get(1)?,
                project_id: row.try_get(2)?,
                machine_id: row.try_get(3)?,
            })
        })
        .collect::<Result<Vec<_>, TransactionError>>()?;
    let mut released = if candidates.is_empty() {
        Vec::new()
    } else {
        terminals.released_handoff_sessions(tx, &candidates).await?
    };
    // Only the locked candidates were asked about.
    released.retain(|id| {
        candidates
            .iter()
            .any(|candidate| candidate.session_id == *id)
    });
    let selected = due.map_or(&[][..], |due| due.selected);
    let held = held_by_a_running_cli(tx, settings.machine_id, selected).await?;
    tx.query(
        &format!(
            "UPDATE sessions SET status = 'expired', updated_at = CURRENT_TIMESTAMP
             WHERE {WAITING}
               AND (session_type IS DISTINCT FROM 'terminal'
                    OR (NULLIF(terminal_context ->> 'gobby_terminal_id', '') IS NULL
                        AND NOT (id = ANY($3)))
                    OR id = ANY($1))
               AND ($2::uuid IS NULL OR id = $2)
             {CHANGED}"
        ),
        &[&released, &only, &held],
    )
    .await
}

/// This machine's live sessions that are the one session of a CLI that still runs. A quiet
/// CLI has not ended, so its session is not stale. Where two live sessions name one process,
/// nothing says which of them the CLI holds, so neither is spared. The sessions `selected`
/// with this one still count after they expired, or the last of them would be spared.
async fn held_by_a_running_cli(
    tx: &Transaction<'_>,
    machine_id: Option<Uuid>,
    selected: &[Uuid],
) -> Result<Vec<Uuid>, TransactionError> {
    let Some(machine_id) = machine_id else {
        return Ok(Vec::new());
    };
    let mut sessions = Vec::new();
    for row in tx
        .query(
            "SELECT id, terminal_context FROM sessions
             WHERE machine_id = $1 AND (status = ANY($2) OR id = ANY($3))
               AND terminal_context ->> 'parent_pid' IS NOT NULL",
            &[&machine_id, &LIVE_STATUSES.as_slice(), &selected],
        )
        .await?
    {
        if let Value::Object(context) = row.try_get(1)? {
            sessions.push((row.try_get::<_, Uuid>(0)?, context));
        }
    }
    Ok(sessions
        .iter()
        .filter(|(id, context)| {
            !sessions
                .iter()
                .any(|(other, stored)| other != id && same_process(context, stored))
                && recorded_process_runs(context) == Some(true)
        })
        .map(|(id, _)| *id)
        .collect())
}

/// Covers every machine, because a sleeping one expires nothing of its own.
async fn expire_stale(
    tx: &Transaction<'_>,
    settings: &ExpirySettings,
    due: Option<DueSession<'_>>,
) -> Result<Vec<Row>, TransactionError> {
    let selected = due.map_or(&[][..], |due| due.selected);
    let held = held_by_a_running_cli(tx, settings.machine_id, selected).await?;
    tx.query(
        &format!(
            "UPDATE sessions SET status = 'expired', updated_at = CURRENT_TIMESTAMP
             WHERE {STALE} AND NOT (id = ANY($3)) AND ($4::uuid IS NULL OR id = $4)
             {CHANGED}"
        ),
        &[
            &LIVE_STATUSES.as_slice(),
            &settings.stale_hours,
            &held,
            &due.map(|due| due.id),
        ],
    )
    .await
}

async fn expire_empty(
    tx: &Transaction<'_>,
    due: Option<DueSession<'_>>,
) -> Result<Vec<Row>, TransactionError> {
    tx.query(
        &format!(
            "UPDATE sessions SET status = 'expired', updated_at = CURRENT_TIMESTAMP
             WHERE {EMPTY} AND ($2::uuid IS NULL OR id = $2)
             {CHANGED}"
        ),
        &[&LIVE_STATUSES.as_slice(), &due.map(|due| due.id)],
    )
    .await
}

/// Keeps every session that another row still names. The pinned schema has no
/// `pending_approvals` table, so, like Python, that check runs only where the column exists.
async fn prune_empty(tx: &Transaction<'_>) -> Result<Vec<Row>, TransactionError> {
    let has_approvals: bool = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns
                 WHERE table_schema = current_schema() AND table_name = 'pending_approvals'
                   AND column_name = 'session_id')",
            &[],
        )
        .await?
        .try_get(0)?;
    let approvals = if has_approvals {
        "AND NOT EXISTS (SELECT 1 FROM pending_approvals ref WHERE ref.session_id = sessions.id)"
    } else {
        ""
    };
    let eligible = format!(
        "status = 'expired' AND source <> 'system' AND COALESCE(message_count, 0) = 0
               AND transcript_path IS NULL AND updated_at < NOW() - INTERVAL '1 hour'
               AND (pending_session_end IS NULL
                    OR pending_session_end - 'superseded_keys' = '{{}}'::jsonb)
               AND NOT EXISTS (SELECT 1 FROM sessions ref WHERE ref.parent_session_id = sessions.id)
               AND NOT EXISTS (SELECT 1 FROM tasks ref
                   WHERE ref.created_in_session_id = sessions.id
                      OR ref.closed_in_session_id = sessions.id
                      OR ref.claimed_by_session_id = sessions.id)
               AND NOT EXISTS (SELECT 1 FROM memories ref WHERE ref.source_session_id = sessions.id)
               AND NOT EXISTS (SELECT 1 FROM agent_runs ref
                   WHERE ref.parent_session_id = sessions.id
                      OR ref.child_session_id = sessions.id
                      OR ref.claimed_session_id = sessions.id)
               AND NOT EXISTS (SELECT 1 FROM workflow_audit_log ref
                   WHERE ref.session_id = sessions.id)
               AND NOT EXISTS (SELECT 1 FROM session_variables sv
                   WHERE sv.session_id = sessions.id AND {HAS_UNCLAIMED_EDITS})
               {approvals}"
    );
    // Edit writers lock the session before updating its ledger. Skip held rows and
    // recheck eligibility with a fresh snapshot after acquiring our own locks.
    let locked_ids = tx
        .query(
            &format!("SELECT id FROM sessions WHERE {eligible} ORDER BY id FOR UPDATE SKIP LOCKED"),
            &[],
        )
        .await?
        .into_iter()
        .map(|row| row.try_get::<_, Uuid>(0))
        .collect::<Result<Vec<_>, _>>()?;
    if locked_ids.is_empty() {
        return Ok(Vec::new());
    }
    tx.query(
        &format!("DELETE FROM sessions WHERE id = ANY($1) AND {eligible} {CHANGED}"),
        &[&locked_ids],
    )
    .await
}
