//! Shared handoff-marker transitions.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

pub async fn clear_turn_end_pending(
    _pool: &Pool,
    _session_id: Uuid,
    _attempt_id: &str,
) -> Result<bool, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Handoff state is unavailable",
    ))
}

pub async fn restore_staged_handoff(
    _pool: &Pool,
    _session_id: Uuid,
    _attempt_id: &str,
    _failure_result: Option<Value>,
) -> Result<bool, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Handoff state is unavailable",
    ))
}

pub async fn retire_legacy_clear_handoff(
    _pool: &Pool,
    _session_id: Uuid,
) -> Result<bool, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Handoff state is unavailable",
    ))
}
