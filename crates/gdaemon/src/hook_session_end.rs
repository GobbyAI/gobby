//! Dormant binding for the agent run's session-end termination.

use gobby_agents::runs::{RunReadError, completion::CompletionDelivery};
use gobby_agents::termination::{
    EndedRunAction, EndedRunOutcome, EndedSessionRun, SandboxViolations,
    terminate_ended_session_run,
};
use gobby_core::postgres_pool::Pool;
use gobby_ingress::sessions::managed::AdmittedSessionEndRun;
use gobby_sessions::{mutate::StatusSink, processor::Processor};
use uuid::Uuid;

/// Unregister the admitted session after SessionEnd reaches its handler.
pub fn unregister_session_end_processor(processor: &Processor, admitted_session_id: Uuid) {
    processor.unregister(admitted_session_id);
}

/// Forward the session-end request to its owner. The entry has no production caller yet.
pub async fn terminate_session_end(
    pool: &Pool,
    delivery: &dyn CompletionDelivery,
    sessions: StatusSink,
    request: &EndedSessionRun<'_>,
) -> Result<EndedRunOutcome, RunReadError> {
    terminate_ended_session_run(pool, delivery, sessions, request).await
}

/// Termination details prepared by the caller for an admitted SessionEnd.
pub struct SessionEndTermination<'a> {
    pub action: EndedRunAction<'a>,
    pub result: Option<&'a str>,
    pub tool_calls_count: i32,
    pub turns_used: i32,
    pub sandbox_violations: Option<SandboxViolations>,
    pub held_terminals: &'a [Uuid],
}

/// Terminate the run admitted for this delivery, with the owner's locked binding recheck.
pub async fn terminate_admitted_session_end(
    pool: &Pool,
    delivery: &dyn CompletionDelivery,
    sessions: StatusSink,
    admission: AdmittedSessionEndRun,
    termination: SessionEndTermination<'_>,
) -> Result<EndedRunOutcome, RunReadError> {
    let request = EndedSessionRun {
        run_id: admission.run_id(),
        session_id: admission.session_id(),
        action: termination.action,
        result: termination.result,
        tool_calls_count: termination.tool_calls_count,
        turns_used: termination.turns_used,
        sandbox_violations: termination.sandbox_violations,
        held_terminals: termination.held_terminals,
    };
    terminate_session_end(pool, delivery, sessions, &request).await
}
