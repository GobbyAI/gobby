//! The session-end lane: the session processor slot and the end services. The lane builds the
//! processor over its own host; building it starts no poll loop and registers no session.
//! The end services read and write only inside the admitted owner's scope; the door, which
//! holds the event, admits the ended run.

use std::sync::Arc;

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use anyhow::anyhow;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use gobby_agents::runs::completion::CompletionDelivery;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use gobby_agents::session_end_decision::SessionEndAction;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use gobby_agents::termination::{EndedRunAction, EndedRunOutcome};
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use gobby_core::postgres_pool::Pool;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use gobby_sessions::hook_rows::HookMutationScope;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::processor::Processor;

use super::LaneHandles;
use crate::hook_handlers::composer::end_ports::{EndDecision, EndServices};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use crate::hook_session_end::{
    RowEndedRun, SessionEndReleases, SessionEndTermination, terminate_session_end_run,
};
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;

mod decision;
mod host;
mod services;
#[cfg(test)]
mod tests;

pub(super) fn processor(handles: &LaneHandles) -> Option<Arc<Processor>> {
    processor_with(handles, WorkerOps::clone(&handles.worker_ops))
}

/// The processor whose transcript mirror reaches the worker through `ops`.
fn processor_with<C: WorkerChannel + Send + Sync + 'static>(
    handles: &LaneHandles,
    ops: WorkerOps<C>,
) -> Option<Arc<Processor>> {
    // The transcript-processing job's index cache (sessions_jobs.rs); the processor keeps its
    // own indexes below it.
    let cache_dir = handles.home.join("cache").join("transcript-indexes");
    let host = host::EndProcessorHost::new(handles, ops);
    Some(Arc::new(Processor::new(Arc::new(host), cache_dir)))
}

pub(super) fn end_services(handles: &LaneHandles) -> Arc<dyn EndServices + Send + Sync> {
    Arc::new(services::LaneEnd::new(handles))
}

/// Complete `run`, which the unhealthy sweep found with a dead terminal after its child session
/// completed its last turn, as Python's `complete_agent_run` does
/// (`session_coordinator.py:471`). It decides the run as an admitted SessionEnd does, within
/// the child session's `scope`, then settles it through [`terminate_session_end_run`]. It never
/// calls or changes the door's admission, so it runs while the lane's `admit_run` answers
/// `Ok(None)`.
///
/// Preconditions, from sec-23402-5140-item3-c: `run` and `scope` come from the run's own row,
/// read in the same pass after Python's four guards; `attested_turns` is 0 for a run of this
/// machine and the child's turn generation for a node's run. Python flushes no transcript
/// here, so neither does this. A run that cannot be decided is an error and ends nothing.
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
pub(crate) async fn complete_dead_run(
    handles: &LaneHandles,
    delivery: &dyn CompletionDelivery,
    sessions: StatusSink,
    run: RowEndedRun,
    scope: HookMutationScope,
    attested_turns: u32,
    releases: &dyn SessionEndReleases,
) -> anyhow::Result<EndedRunOutcome> {
    // The sweep has no door to admit the run, so it checks the binding the door checks before
    // deciding: a session that names another run is left as it is. The settle rechecks it
    // under its locks.
    match still_bound(&handles.pool, &run, scope).await? {
        None => return Ok(EndedRunOutcome::NotFound),
        Some(false) => return Ok(EndedRunOutcome::SessionNotBound),
        Some(true) => {}
    }
    // The decision reads the session and its scope only; the sweep holds no hook event, so
    // it has no provider source or external id to name.
    let owner = WakeBinding {
        session: run.session_id,
        scope,
        source: "",
        external_id: "",
    };
    let EndDecision {
        decision,
        sandbox_violations,
        held_terminals,
    } = services::LaneEnd::new(handles)
        .decision(owner, run.run_id, Some(attested_turns))
        .await
        .map_err(|error| anyhow!("the dead run could not be decided: {error}"))?;
    let action = match &decision.action {
        SessionEndAction::Complete => EndedRunAction::Complete,
        SessionEndAction::Fail { reason } => EndedRunAction::Fail { reason },
    };
    let termination = SessionEndTermination {
        action,
        result: Some(&decision.result),
        tool_calls_count: decision.tool_calls_count,
        turns_used: decision.turns_used,
        sandbox_violations,
        held_terminals: &held_terminals,
    };
    Ok(terminate_session_end_run(
        &handles.pool,
        delivery,
        sessions,
        run,
        termination,
        releases,
    )
    .await?)
}

/// Whether `run`'s session still names it, in `scope`, and the run names that session as its
/// child or names none yet (spawn records the child after launch). `None` when the run is gone.
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
async fn still_bound(
    pool: &Pool,
    run: &RowEndedRun,
    scope: HookMutationScope,
) -> anyhow::Result<Option<bool>> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT (r.child_session_id IS NULL OR r.child_session_id = $2)
                 AND EXISTS (SELECT 1 FROM sessions AS s WHERE s.id = $2 AND s.agent_run_id = r.id
                     AND s.machine_id = $3 AND s.project_id = $4)
             FROM agent_runs AS r WHERE r.id = $1",
            &[
                &run.run_id,
                &run.session_id,
                &scope.machine_id,
                &scope.project_id,
            ],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}
