use std::time::SystemTime;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::{State, get_for_update};
use uuid::Uuid;

use crate::capture::{
    EndBinding, EndedRun, RunTerminal, RunTermination, StopFailure, TerminalIncarnation,
    end_bound_run, stop_recorded,
};
use crate::runs::RunReadError;
use crate::termination::{Admitted, IntentOutcome, release_intent, store_intent, superseded};

/// Identity observed by a monitor before it acts on a run.
pub struct MonitorBinding {
    pub machine_id: Uuid,
    pub started_at: Option<SystemTime>,
    pub child_session_id: Option<Uuid>,
    pub terminal: TerminalIncarnation,
}

/// End a selected monitor candidate with its observed terminal attempt still bound.
pub async fn end_monitor_run(
    pool: &Pool,
    terminal: &dyn RunTerminal,
    sessions: StatusSink,
    binding: &MonitorBinding,
    request: &RunTermination<'_>,
) -> Result<Option<EndedRun>, StopFailure> {
    let intent = &request.intent;
    let run_id = intent.run_id;
    let recorded = pool
        .fenced_transaction(None, async |tx| {
            if !qualifies(tx, run_id, binding).await? {
                return Ok(None);
            }
            let IntentOutcome::Recorded(state) = store_intent(tx, intent).await? else {
                return Ok(None);
            };
            let requested_at: Option<SystemTime> = tx
                .query_one(
                    "SELECT termination_requested_at FROM agent_runs WHERE id = $1",
                    &[&run_id],
                )
                .await?
                .get(0);
            Ok::<_, RunReadError>(Some((state, requested_at)))
        })
        .await
        .map_err(StopFailure::Storage)?;
    let Some((state, requested_at)) = recorded else {
        return Ok(None);
    };
    let requested_at = requested_at.ok_or(StopFailure::NotFound)?;

    let admitted = Admitted {
        terminal_id: Some(binding.terminal.terminal_id),
        started_at: binding.started_at,
        child_session: Some(binding.child_session_id),
        requested_at: Some(Some(requested_at)),
        terminal_attempt: Some(binding.terminal.attempt_generation),
    };
    // The durable intent still belongs to the run if the daemon exits before dispatch.
    let stopped = match stop_recorded(
        pool,
        terminal,
        intent,
        state,
        Some(&admitted),
        Some(&binding.terminal),
    )
    .await
    {
        Err(StopFailure::OtherAttempt) => {
            release_intent(pool, intent, requested_at, None)
                .await
                .map_err(StopFailure::Storage)?;
            return Ok(None);
        }
        Err(StopFailure::CaptureConflict)
            if superseded(pool, run_id, &admitted)
                .await
                .map_err(StopFailure::Storage)? =>
        {
            release_intent(pool, intent, requested_at, None)
                .await
                .map_err(StopFailure::Storage)?;
            return Ok(None);
        }
        stopped => stopped?,
    };
    let (ended, _) = end_bound_run(
        pool,
        sessions,
        request,
        &stopped,
        None,
        Some(&admitted),
        EndBinding::Sweep {
            machine_id: binding.machine_id,
            terminal: Some(&binding.terminal),
        },
    )
    .await?;
    if !ended.ended_here {
        release_intent(pool, intent, requested_at, Some(&admitted))
            .await
            .map_err(StopFailure::Ending)?;
    }
    Ok(ended.ended_here.then_some(ended))
}

async fn qualifies(
    tx: &Transaction<'_>,
    run_id: Uuid,
    binding: &MonitorBinding,
) -> Result<bool, RunReadError> {
    let eligible = tx
        .query_opt(
            "SELECT 1 FROM agent_runs
          WHERE id = $1 AND machine_id = $2 AND terminal_id = $3
            AND started_at IS NOT DISTINCT FROM $4
            AND child_session_id IS NOT DISTINCT FROM $5
            AND status IN ('pending', 'running')
            AND pending_terminal_action IS NULL
            AND (resume_metadata_json -> 'reconciliation_pending') IS DISTINCT FROM 'true'::jsonb
            AND COALESCE(resume_metadata_json ->> 'daemon_stop_resume_phase', '')
                NOT IN ('prepared', 'launch_requested', 'runtime_persisted')
          FOR UPDATE",
            &[
                &run_id,
                &binding.machine_id,
                &binding.terminal.terminal_id,
                &binding.started_at,
                &binding.child_session_id,
            ],
        )
        .await?
        .is_some();
    if !eligible {
        return Ok(false);
    }
    let terminal = get_for_update(tx, binding.terminal.terminal_id).await?;
    let valid_terminal = terminal.is_some_and(|terminal| {
        terminal.machine_id == binding.machine_id
            && terminal.agent_run_id == Some(run_id)
            && matches!(terminal.state, State::Pending | State::Live)
            && terminal.attempt_generation == binding.terminal.attempt_generation
    });
    if !valid_terminal {
        return Ok(false);
    }
    if let Some(child) = binding.child_session_id {
        return Ok(tx
            .query_opt(
                "SELECT 1 FROM sessions WHERE id = $1 AND machine_id = $2 FOR UPDATE",
                &[&child, &binding.machine_id],
            )
            .await?
            .is_some());
    }
    Ok(true)
}
