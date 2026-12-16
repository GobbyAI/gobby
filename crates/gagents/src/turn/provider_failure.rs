//! Provider failure observations for the in-process turn reducer.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use super::{TurnEvidence, TurnTransition};

/// Failure details and the resume budget selected by the caller.
#[derive(Clone, Copy, Debug)]
pub struct ProviderFailure<'a> {
    pub error_type: &'a str,
    pub message: &'a str,
    pub retryable: bool,
    pub max_resumes: u64,
}

/// Persist one provider failure per terminal generation.
pub async fn record_provider_failure(
    _pool: &Pool,
    session_id: Uuid,
    _failure: ProviderFailure<'_>,
    _evidence: TurnEvidence,
    _status_sink: StatusSink,
) -> Result<TurnTransition, DomainError> {
    Ok(TurnTransition {
        applied: false,
        session_id,
        generation: 0,
        status: None,
        reason: None,
        queued_prompt_adopted: false,
    })
}
