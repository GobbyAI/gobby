//! Who may stop or kill another seat's agent run, ported from
//! `src/gobby/agents/termination_authority.py`. Daemon-internal terminations do not pass
//! through it. Dormant: no production caller yet.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

use crate::messaging::admission::DefinitionSource;

/// Declared in a definition's `capabilities` to stop or kill any seat's run.
pub const STOP_ANY_SEAT: &str = "stop_any_seat";

/// The refusal code returned before any signal or cancel.
pub const NOT_OWNED_ERROR: &str = "agent_stop_not_owned";

/// Whether `caller` may stop or kill a run.
///
/// Admits, in order: a request with no caller session, which only an operator-authenticated
/// request can be; the run's own session; a caller on the spawner chain, starting at the
/// run's recorded spawner; and a caller whose definition holds [`STOP_ANY_SEAT`] or who is
/// an unspawned operator terminal. `Err` is a storage failure and admits nobody.
pub async fn caller_may_terminate(
    _pool: &Pool,
    _definitions: &dyn DefinitionSource,
    _caller: Option<Uuid>,
    _spawner: Uuid,
    _run_session: Option<Uuid>,
) -> Result<bool, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Internal,
        "not implemented",
    ))
}

/// The refusal both termination tools return for a run the caller does not own.
pub fn not_owned_refusal(_run_id: &str) -> Value {
    Value::Null
}

/// The refusal for a parent session's helper runs the caller does not own.
pub fn helpers_not_owned_refusal(_parent_session_id: &str) -> Value {
    Value::Null
}
