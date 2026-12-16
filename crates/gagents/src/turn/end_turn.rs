//! Terminal observations for the in-process turn reducer.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::mutate::StatusSink;
use uuid::Uuid;

use super::{QueuedPromptObservation, TurnDisposition, TurnEvidence, TurnTransition};

/// Apply terminal evidence and an optional queued prompt observed before the transaction.
pub async fn end_turn(
    _pool: &Pool,
    session_id: Uuid,
    _disposition: TurnDisposition,
    _evidence: TurnEvidence,
    _queued_prompt: Option<QueuedPromptObservation>,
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
