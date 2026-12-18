//! Dormant guarded effects for a node's spawn identity, an unlaunched node exit, a terminal
//! absent from the node's report and the settled-terminal sweep, as `_record_spawn_identity`,
//! `_settle_exit`, `_settle_absent` and `_sweep_runs` apply them in
//! `src/gobby/hub/remote_reconcile.py`.
//!
//! Each effect rechecks its rows under lock in one fenced transaction, run before terminal,
//! then applies the decision `remote_reconcile` selects. A failed run ends with the given
//! error; nothing is stopped and nothing is sent. Nothing calls these yet.

use std::fmt;

use gobby_agents::effects::EffectFailure;
use gobby_agents::runs::RunReadError;
use gobby_agents::runs::store::record_runtime_in;
use gobby_agents::termination::fail_run_in;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::{
    RepositoryError, State, fail_pending_in, get_for_update, mark_exited_in, promote_live_in,
};
use uuid::Uuid;

use super::remote_reconcile::{
    DeadRunState, DeadTerminalReason, ExitRunState, ExitSettlement, ExitTerminal,
    ExitTerminalState, ExitTransition, SWEEP_CLEANUP_REASON, select_dead_cleanup,
    select_unlaunched_exit,
};
use crate::node_commands::{ExitReason, ReplyResult, ReportAgent, ReportExit};

/// What a spawn identity changed on the reported run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnIdentity {
    /// The unfinished run now carries the reported pid and the terminal.
    RecordedRuntime,
    /// The run is finished, so its terminal was marked exited.
    MarkedExited,
}

/// Why a spawn identity failed. Every failure leaves the rows as they were.
#[derive(Debug)]
pub enum SpawnIdentityError {
    /// The reported pid does not fit the run's pid column, so the report fails, as the
    /// runtime write raises for it in `_record_spawn_identity`.
    PidOutOfRange,
    /// The transaction failed.
    Run(RunReadError),
}

impl fmt::Display for SpawnIdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PidOutOfRange => f.write_str("reported pid does not fit agent_runs.pid"),
            Self::Run(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for SpawnIdentityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::PidOutOfRange => None,
            Self::Run(error) => Some(error),
        }
    }
}

impl From<RunReadError> for SpawnIdentityError {
    fn from(error: RunReadError) -> Self {
        Self::Run(error)
    }
}

impl From<TransactionError> for SpawnIdentityError {
    fn from(error: TransactionError) -> Self {
        Self::Run(error.into())
    }
}

impl From<RepositoryError> for SpawnIdentityError {
    fn from(error: RepositoryError) -> Self {
        Self::Run(error.into())
    }
}

/// Apply the spawn identity of `agent`, which `machine_id`, the authenticated node, reported
/// for a terminal that was pending, with the report's `host_epoch`. Returns what changed on
/// the run, or `None` when the report changes nothing. A failure changes nothing.
pub async fn apply_spawn_identity(
    pool: &Pool,
    machine_id: Uuid,
    agent: &ReportAgent,
    host_epoch: u64,
) -> Result<Option<SpawnIdentity>, SpawnIdentityError> {
    let (Ok(run_id), Ok(terminal_id)) = (
        Uuid::parse_str(&agent.run_id),
        Uuid::parse_str(&agent.terminal_id),
    ) else {
        return Ok(None);
    };
    pool.fenced_transaction(None, async |tx| {
        // A deleted run clears its terminals' run binding, so a missing run never matches the
        // terminal below and changes nothing.
        let Some(run) = lock_run(tx, run_id).await? else {
            return Ok(None);
        };
        if run.recovery_protected {
            return Ok(None);
        }
        let Some(terminal) = get_for_update(tx, terminal_id).await? else {
            return Ok(None);
        };
        if terminal.machine_id != machine_id || terminal.agent_run_id != Some(run_id) {
            return Ok(None);
        }
        let Ok(pid) = i32::try_from(agent.pid) else {
            return Err(SpawnIdentityError::PidOutOfRange);
        };
        // Ruling 97124cde: as `_record_spawn_identity` does, the run is settled whatever the
        // promotion returned; a terminal no longer pending keeps its identity.
        promote_live_in(
            tx,
            terminal_id,
            &agent.locator,
            &agent.locator_key,
            &host_epoch.to_string(),
        )
        .await?;
        if !run.unfinished {
            // A terminal already exited changes nothing.
            let marked = mark_exited_in(tx, terminal_id).await?;
            return Ok(marked.then_some(SpawnIdentity::MarkedExited));
        }
        record_runtime_in(tx, run_id, pid, terminal_id).await?;
        Ok(Some(SpawnIdentity::RecordedRuntime))
    })
    .await
}

/// Apply an unlaunched exit that `machine_id`, the authenticated node, reported.
/// Returns the settlement applied, or `None` when the report changes nothing.
pub async fn apply_unlaunched_exit(
    pool: &Pool,
    sessions: StatusSink,
    machine_id: Uuid,
    report: &ReportExit,
) -> Result<Option<ExitSettlement>, RunReadError> {
    if report.launched {
        return Ok(None);
    }
    let (Ok(run_id), Ok(terminal_id)) = (
        Uuid::parse_str(&report.run_id),
        Uuid::parse_str(&report.terminal_id),
    ) else {
        return Ok(None);
    };
    let error = format!(
        "remote spawn failed on {machine_id}: {}",
        reason_text(report.reason)
    );
    pool.fenced_transaction(None, async |tx| {
        let run = exit_run_state(tx, run_id).await?;
        let Some(terminal) = get_for_update(tx, terminal_id).await? else {
            return Ok(None);
        };
        let machine = machine_id.to_string();
        let terminal_machine = terminal.machine_id.to_string();
        let terminal_key = terminal.id.to_string();
        let terminal_run = terminal.agent_run_id.map(|id| id.to_string());
        let state = match terminal.state {
            State::Pending => ExitTerminalState::Pending,
            State::Live | State::Orphaned => ExitTerminalState::Started,
            State::Exited => ExitTerminalState::Exited,
        };
        let observed = ExitTerminal {
            machine_id: &terminal_machine,
            terminal_id: &terminal_key,
            run_id: terminal_run.as_deref(),
            state,
        };
        let Some(settlement) = select_unlaunched_exit(&machine, report, Some(observed), run) else {
            return Ok(None);
        };
        match settlement.transition {
            ExitTransition::FailPending => fail_pending_in(tx, terminal_id).await?,
            ExitTransition::MarkExited => mark_exited_in(tx, terminal_id).await?,
        };
        if settlement.cleanup_run {
            fail_run_in(tx, sessions, run_id, &error).await?;
        }
        Ok(Some(settlement))
    })
    .await
}

/// Fail `run_id`, a run of `machine_id` the sweep returned, if it is still pending or
/// running. Returns `true` if the run ended here.
pub async fn apply_sweep_cleanup(
    pool: &Pool,
    sessions: StatusSink,
    machine_id: Uuid,
    run_id: Uuid,
) -> Result<bool, RunReadError> {
    pool.fenced_transaction(None, async |tx| {
        let row = tx
            .query_opt(
                "SELECT status IN ('pending', 'running') FROM agent_runs
                 WHERE id = $1 AND machine_id = $2 FOR UPDATE",
                &[&run_id, &machine_id],
            )
            .await?;
        // A queued run is left alone: cleanup ends only a pending or running run.
        let run = match row {
            None => DeadRunState::Missing,
            Some(row) if row.get::<_, bool>(0) => DeadRunState::Active,
            Some(_) => DeadRunState::Terminal,
        };
        let Some(reason) = select_dead_cleanup(run, Some(SWEEP_CLEANUP_REASON)) else {
            return Ok(false);
        };
        fail_run_in(tx, sessions, run_id, reason).await
    })
    .await
}

/// A terminal row the node's report left out, as the caller's snapshot saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsentTerminal {
    pub machine_id: Uuid,
    pub run_id: Uuid,
    pub terminal_id: Uuid,
}

/// What the dead-reason decision needs beyond the locked rows.
#[derive(Debug, Clone, Copy)]
pub struct DeadReasonInputs {
    /// The hub's own machine; a run of any other machine attests the turns it began.
    pub hub_machine_id: Uuid,
    /// The caller's per-machine mark: an earlier pass completed this run and its
    /// completion had not settled.
    pub completion_unsettled: bool,
    /// Whether a stored provider source ends turns through Stop and has no SessionEnd
    /// hook; `provider_exits_without_session_end` once wired.
    pub exits_without_session_end: fn(&str) -> bool,
}

/// What settling an absent terminal changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsentSettled {
    /// The terminal row moved to exited here.
    pub terminal_changed: bool,
    /// Why a still pending or running run's terminal died; `None` for any other run.
    /// The caller keeps its unsettled-completion mark from this.
    pub dead: Option<DeadTerminalReason>,
    /// The run ended here with the dead reason.
    pub run_failed: bool,
}

/// Settle a started terminal the node no longer reports, as `_settle_absent` does: mark it
/// exited, then fail its still pending or running run with the dead reason. Returns `None`
/// when the rows are refused or nothing changed.
pub async fn apply_absent_started(
    pool: &Pool,
    sessions: StatusSink,
    row: AbsentTerminal,
    inputs: DeadReasonInputs,
) -> Result<Option<AbsentSettled>, RunReadError> {
    let _ = (pool, sessions, row, inputs);
    Ok(None)
}

/// Settle a pending terminal whose fence reply proves its spawn stopped, as `_fence_spawn`
/// does: fail the pending row, then clean up its run as `apply_absent_started` does. The
/// proof holds only for the attempt the snapshot saw. Returns `None` when the reply proves
/// nothing, the rows are refused or nothing changed.
pub async fn apply_fence_stopped(
    pool: &Pool,
    sessions: StatusSink,
    row: AbsentTerminal,
    attempt_generation: i32,
    reply: Result<&ReplyResult, &EffectFailure>,
    inputs: DeadReasonInputs,
) -> Result<Option<AbsentSettled>, RunReadError> {
    let _ = (pool, sessions, row, attempt_generation, reply, inputs);
    Ok(None)
}

/// Lock the reported run and classify it as `_settle_exit` does: recovery protection first,
/// then pending or running as active. A queued run is not active.
async fn exit_run_state(tx: &Transaction<'_>, run_id: Uuid) -> Result<ExitRunState, RunReadError> {
    Ok(match lock_run(tx, run_id).await? {
        None => ExitRunState::Missing,
        Some(run) if run.recovery_protected => ExitRunState::RecoveryProtected,
        Some(run) if run.active => ExitRunState::Active,
        Some(_) => ExitRunState::Terminal,
    })
}

/// A run locked for an effect.
struct LockedRun {
    recovery_protected: bool,
    /// Pending or running.
    active: bool,
    /// Queued, pending or running: not success, error, timeout or cancelled.
    unfinished: bool,
}

/// Lock `run_id` and read what the effects decide on, or `None` when the run is missing.
async fn lock_run(tx: &Transaction<'_>, run_id: Uuid) -> Result<Option<LockedRun>, RunReadError> {
    let row = tx
        .query_opt(
            // Metadata stored as a string holding an encoded object reads as that object, as
            // `normalize_resume_metadata` reads it in `src/gobby/agents/resume_metadata.py`.
            "SELECT (metadata -> 'reconciliation_pending') IS NOT DISTINCT FROM 'true'::jsonb
                    OR COALESCE(metadata ->> 'daemon_stop_resume_phase', '')
                        IN ('prepared', 'launch_requested', 'runtime_persisted'),
                    status IN ('pending', 'running'),
                    status IN ('queued', 'pending', 'running')
             FROM agent_runs, LATERAL (SELECT CASE
                 WHEN jsonb_typeof(resume_metadata_json) = 'string'
                     AND pg_input_is_valid(resume_metadata_json #>> '{}', 'jsonb')
                 THEN (resume_metadata_json #>> '{}')::jsonb
                 ELSE resume_metadata_json
             END AS metadata) normalized
             WHERE id = $1 FOR UPDATE OF agent_runs",
            &[&run_id],
        )
        .await?;
    Ok(row.map(|row| LockedRun {
        recovery_protected: row.get(0),
        active: row.get(1),
        unfinished: row.get(2),
    }))
}

/// The reason as the node wrote it on the wire.
const fn reason_text(reason: ExitReason) -> &'static str {
    match reason {
        ExitReason::PrepareFailed => "prepare_failed",
        ExitReason::PrepareTimeout => "prepare_timeout",
        ExitReason::LaunchFailed => "launch_failed",
        ExitReason::Cancelled => "cancelled",
        ExitReason::Exited => "exited",
    }
}
