//! Dormant binding for the agent run's session-end termination.

use gobby_agents::runs::{RunReadError, completion::CompletionDelivery};
use gobby_agents::termination::{EndedRunOutcome, EndedSessionRun, terminate_ended_session_run};
use gobby_core::postgres_pool::Pool;

/// Forward the session-end request to its owner. The entry has no production caller yet.
pub async fn terminate_session_end(
    pool: &Pool,
    delivery: &dyn CompletionDelivery,
    request: &EndedSessionRun<'_>,
) -> Result<EndedRunOutcome, RunReadError> {
    terminate_ended_session_run(pool, delivery, request).await
}
