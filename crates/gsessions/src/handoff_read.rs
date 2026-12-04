//! The Sessions handoff read interface.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use uuid::Uuid;

#[derive(Default)]
pub struct HandoffRead<'a> {
    pub agent_run_id: Option<&'a str>,
    pub failed_attempt_id: Option<&'a str>,
    pub reconcile_late_compact: bool,
}

/// Clears the matching attention entry after a committed late delivery.
pub trait CompactFailureAttention: Send + Sync {
    fn clear<'a>(
        &'a self,
        session_id: Uuid,
        reason: &'a str,
    ) -> BoxFut<'a, Result<(), DomainError>>;
}

pub async fn get_handoff(
    _pool: &Pool,
    _caller: Option<Uuid>,
    _selection: HandoffRead<'_>,
    _attention: Option<&dyn CompactFailureAttention>,
) -> Result<Value, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Handoff reader is unavailable",
    ))
}
