//! The session-end lane: the session processor slot and the end services. The lane builds the
//! processor over its own host; building it starts no poll loop and registers no session.
//! The end services read and write only inside the admitted owner's scope; the door, which
//! holds the event, admits the ended run.

use std::sync::Arc;

use gobby_agents::runs::completion::CompletionDelivery;
use gobby_agents::termination::EndedRunOutcome;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::mutate::StatusSink;
use gobby_sessions::processor::Processor;

use super::LaneHandles;
use crate::hook_handlers::composer::end_ports::EndServices;
use crate::hook_session_end::{RowEndedRun, SessionEndReleases, terminate_session_end_run};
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
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "dormant until GREEN 5140 wires the unhealthy sweep"
    )
)]
pub(crate) async fn complete_dead_run(
    handles: &LaneHandles,
    delivery: &dyn CompletionDelivery,
    sessions: StatusSink,
    run: RowEndedRun,
    scope: HookMutationScope,
    attested_turns: u32,
    releases: &dyn SessionEndReleases,
) -> anyhow::Result<EndedRunOutcome> {
    let _ = (
        handles,
        delivery,
        sessions,
        run,
        scope,
        attested_turns,
        releases,
        terminate_session_end_run,
    );
    unimplemented!("GREEN 5140")
}
