//! Schedules the cancellation of a spawned session's run when its CLI clears, as
//! `stop_spawned_clear` does in `src/gobby/hooks/event_handlers/clear_identity.py`.
//!
//! Dormant. A spawned clear has no successor, so its run is cancelled. Python hands the
//! cancellation to the daemon loop; here the run's existing termination intent is recorded,
//! and the termination retry owner ([`crate::retry`]) carries it out. Nothing else stops,
//! captures or ends the run.

use std::fmt;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_terminals::repository::get_for_update;
use uuid::Uuid;

use crate::runs::{RunReadError, RunStatus, TerminalAction};
use crate::termination::{IntentOutcome, TerminationIntent, bind_intent, store_intent};

/// The cleared session as the caller admitted it. Every field must still match the stored
/// row, or nothing is scheduled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearedSession<'a> {
    pub id: Uuid,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub source: &'a str,
    pub external_id: &'a str,
    /// The stored `sessions.session_type`.
    pub session_type: &'a str,
    /// The stored `sessions.status`, as the caller read it.
    pub status: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnedClear {
    /// The run's cancel intent is recorded, for the retry owner to carry out.
    Scheduled { run_id: Uuid },
    /// The run had already ended, so nothing was recorded.
    RunNotActive { run_id: Uuid, status: RunStatus },
    /// The bound run is gone, or its recorded child is another session, so nothing was
    /// recorded.
    RunMissing { run_id: Uuid },
    /// The session was not spawned, so a clear keeps it.
    Unmanaged,
}

/// Why no cancellation could be scheduled. Nothing was recorded.
#[derive(Debug)]
pub enum SpawnedClearUnavailable {
    SessionMissing,
    /// The stored session no longer matches the one the caller admitted.
    SessionChanged,
    /// The session was spawned but is bound to no run.
    SpawnedWithoutRun,
    Storage(RunReadError),
}

impl fmt::Display for SpawnedClearUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionMissing => f.write_str("the cleared session no longer exists"),
            Self::SessionChanged => f.write_str("the cleared session changed since admission"),
            Self::SpawnedWithoutRun => f.write_str("spawned clear has no bound agent run"),
            Self::Storage(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for SpawnedClearUnavailable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::SessionMissing | Self::SessionChanged | Self::SpawnedWithoutRun => None,
        }
    }
}

impl From<RunReadError> for SpawnedClearUnavailable {
    fn from(error: RunReadError) -> Self {
        Self::Storage(error)
    }
}

impl From<TransactionError> for SpawnedClearUnavailable {
    fn from(error: TransactionError) -> Self {
        Self::Storage(error.into())
    }
}

/// Checks the cleared session under its row lock, then records its run's cancel intent in
/// the same fenced transaction. Like the termination retry owner, it locks the run, then its
/// terminal, then the session.
pub async fn schedule_spawned_clear(
    pool: &Pool,
    session: &ClearedSession<'_>,
) -> Result<SpawnedClear, SpawnedClearUnavailable> {
    pool.fenced_transaction(None, async |tx| schedule_in(tx, session).await)
        .await
}

async fn schedule_in(
    tx: &Transaction<'_>,
    session: &ClearedSession<'_>,
) -> Result<SpawnedClear, SpawnedClearUnavailable> {
    let Some(bound) = tx
        .query_opt(
            "SELECT agent_run_id FROM sessions WHERE id = $1",
            &[&session.id],
        )
        .await?
    else {
        return Err(SpawnedClearUnavailable::SessionMissing);
    };
    let run_id: Option<Uuid> = bound.get(0);
    // `None` when the run is gone; otherwise the run's recorded child and terminal.
    let mut run = None;
    if let Some(run_id) = run_id {
        run = tx
            .query_opt(
                "SELECT child_session_id, terminal_id FROM agent_runs WHERE id = $1 FOR UPDATE",
                &[&run_id],
            )
            .await?
            .map(|row| (row.get::<_, Option<Uuid>>(0), row.get::<_, Option<Uuid>>(1)));
    }
    // Held so that the intent names the attempt whose session was cleared.
    if let Some((_, Some(terminal_id))) = run {
        get_for_update(tx, terminal_id)
            .await
            .map_err(RunReadError::from)?;
    }
    let Some(row) = tx
        .query_opt(
            "SELECT machine_id, project_id, source, external_id, session_type, status,
                    agent_run_id, agent_depth, spawned_by_agent_id
             FROM sessions WHERE id = $1 FOR UPDATE",
            &[&session.id],
        )
        .await?
    else {
        return Err(SpawnedClearUnavailable::SessionMissing);
    };
    // The binding is compared too, as it may have moved between the read and the lock.
    if row.get::<_, Uuid>(0) != session.machine_id
        || row.get::<_, Uuid>(1) != session.project_id
        || row.get::<_, &str>(2) != session.source
        || row.get::<_, &str>(3) != session.external_id
        || row.get::<_, &str>(4) != session.session_type
        || row.get::<_, Option<&str>>(5) != session.status
        || row.get::<_, Option<Uuid>>(6) != run_id
    {
        return Err(SpawnedClearUnavailable::SessionChanged);
    }
    let Some(run_id) = run_id else {
        let depth: Option<i32> = row.get(7);
        let spawner: Option<&str> = row.get(8);
        return if depth.unwrap_or(0) > 0 || spawner.is_some_and(|spawner| !spawner.is_empty()) {
            Err(SpawnedClearUnavailable::SpawnedWithoutRun)
        } else {
            Ok(SpawnedClear::Unmanaged)
        };
    };
    // A run with no recorded child stays bound to the session that names it, as the
    // termination owner holds.
    match run {
        Some((Some(child), _)) if child != session.id => {
            return Ok(SpawnedClear::RunMissing { run_id });
        }
        Some(_) => {}
        None => return Ok(SpawnedClear::RunMissing { run_id }),
    }
    let intent = TerminationIntent {
        run_id,
        action: TerminalAction::Cancel,
        reason: Some("user_cancelled"),
        result_prefix: None,
    };
    Ok(match store_intent(tx, &intent).await? {
        IntentOutcome::Recorded(_) => {
            bind_intent(tx, run_id).await?;
            SpawnedClear::Scheduled { run_id }
        }
        IntentOutcome::NotActive { status } => SpawnedClear::RunNotActive { run_id, status },
        IntentOutcome::NotFound => SpawnedClear::RunMissing { run_id },
    })
}
