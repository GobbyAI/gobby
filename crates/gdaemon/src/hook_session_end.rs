//! Dormant binding for the agent run's session-end termination.

use gobby_agents::runs::{RunReadError, completion::CompletionDelivery};
use gobby_agents::termination::{EndedRunOutcome, EndedSessionRun, terminate_ended_session_run};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::{mutate::StatusSink, processor::Processor};
use uuid::Uuid;

/// Unregister the admitted session after SessionEnd reaches its handler.
pub fn unregister_session_end_processor(_processor: &Processor, _admitted_session_id: Uuid) {
    // Tests-first scaffolding. The dormant handler operation is not bound yet.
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
