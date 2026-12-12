//! Dormant binding for the agent run's session-end termination.

use gobby_agents::runs::{RunReadError, completion::CompletionDelivery};
use gobby_agents::termination::{EndedRunOutcome, EndedSessionRun};
use gobby_core::postgres_pool::{Pool, TransactionError};

/// Refuse the call until the owner binding is installed. No transaction is opened.
pub async fn terminate_session_end(
    _pool: &Pool,
    _delivery: &dyn CompletionDelivery,
    _request: &EndedSessionRun<'_>,
) -> Result<EndedRunOutcome, RunReadError> {
    Err(RunReadError::Transaction(TransactionError::Aborted))
}
