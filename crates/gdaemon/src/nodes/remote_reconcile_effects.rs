//! Dormant guarded effects for an unlaunched node exit and the settled-terminal sweep,
//! as `_settle_exit` and `_sweep_runs` apply them in `src/gobby/hub/remote_reconcile.py`.
//!
//! Each effect rechecks its rows under lock in one fenced transaction, run before terminal,
//! then applies the decision `remote_reconcile` selects. A failed run ends with the given
//! error; nothing is stopped and nothing is sent. Nothing calls these yet.

use gobby_agents::runs::RunReadError;
use gobby_agents::termination::fail_run_in;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::{State, fail_pending_in, get_for_update, mark_exited_in};
use uuid::Uuid;

use super::remote_reconcile::{
    DeadRunState, ExitRunState, ExitSettlement, ExitTerminal, ExitTerminalState, ExitTransition,
    SWEEP_CLEANUP_REASON, select_dead_cleanup, select_unlaunched_exit,
};
use crate::node_commands::{ExitReason, ReportExit};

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

/// Lock the reported run and classify it as `_settle_exit` does: recovery protection first,
/// then pending or running as active. A queued run is not active.
async fn exit_run_state(tx: &Transaction<'_>, run_id: Uuid) -> Result<ExitRunState, RunReadError> {
    let Some(row) = tx
        .query_opt(
            // Metadata stored as a string holding an encoded object reads as that object, as
            // `normalize_resume_metadata` reads it in `src/gobby/agents/resume_metadata.py`.
            "SELECT (metadata -> 'reconciliation_pending') IS NOT DISTINCT FROM 'true'::jsonb
                    OR COALESCE(metadata ->> 'daemon_stop_resume_phase', '')
                        IN ('prepared', 'launch_requested', 'runtime_persisted'),
                    status IN ('pending', 'running')
             FROM agent_runs, LATERAL (SELECT CASE
                 WHEN jsonb_typeof(resume_metadata_json) = 'string'
                     AND pg_input_is_valid(resume_metadata_json #>> '{}', 'jsonb')
                 THEN (resume_metadata_json #>> '{}')::jsonb
                 ELSE resume_metadata_json
             END AS metadata) normalized
             WHERE id = $1 FOR UPDATE OF agent_runs",
            &[&run_id],
        )
        .await?
    else {
        return Ok(ExitRunState::Missing);
    };
    Ok(if row.get::<_, bool>(0) {
        ExitRunState::RecoveryProtected
    } else if row.get::<_, bool>(1) {
        ExitRunState::Active
    } else {
        ExitRunState::Terminal
    })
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
