use gobby_core::admission::Caller;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::mutate::StatusSink;

/// Operations needed by expiry from the terminal runtime and activity trackers.
pub trait ExpiryTerminal: Send + Sync {
    fn find_tracked(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<Uuid>, DomainError>>;
    fn terminate_tracked(&self, terminal_id: Uuid) -> BoxFut<'_, Result<bool, DomainError>>;
    fn verify_and_terminate_untracked<'a>(
        &'a self,
        context: &'a Map<String, Value>,
    ) -> BoxFut<'a, bool>;
    fn clear_trackers(&self, session_id: Uuid);
}

/// Expire the session after any owned terminal handling has finished.
pub async fn expire_session(
    _pool: Option<&Pool>,
    _caller: &Caller,
    _session_id: Uuid,
    _terminal: &dyn ExpiryTerminal,
    _sink: StatusSink,
) -> Result<Value, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Session expiry is unavailable",
    ))
}
