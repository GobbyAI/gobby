//! Dormant session-end termination entry. The placeholder is inert.

use gobby_core::postgres_pool::{Pool, TransactionError};
use uuid::Uuid;

use crate::runs::{RunStatus, completion::CompletionDelivery};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndedRunAction<'a> {
    Complete,
    Fail { reason: &'a str },
}

#[derive(Debug, Clone, Copy)]
pub struct EndedSessionRun<'a> {
    pub run_id: Uuid,
    pub session_id: Uuid,
    pub action: EndedRunAction<'a>,
    pub result: Option<&'a str>,
    pub tool_calls_count: i32,
    pub turns_used: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndedRunOutcome {
    Terminated {
        status: RunStatus,
    },
    AlreadyTerminal {
        status: RunStatus,
    },
    OwnedByTerminator,
    /// The session is not the run's current session, so neither row nor waiter is touched.
    SessionNotBound,
    NotFound,
}

pub async fn terminate_ended_session_run(
    _pool: &Pool,
    _delivery: &dyn CompletionDelivery,
    _request: &EndedSessionRun<'_>,
) -> Result<EndedRunOutcome, TransactionError> {
    Ok(EndedRunOutcome::NotFound)
}
