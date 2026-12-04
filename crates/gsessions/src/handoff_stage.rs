//! Owner ports for staging an authored handoff.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use uuid::Uuid;

pub struct HandoffTerminal {
    pub backend: String,
    pub target: String,
    pub live: bool,
}

pub struct WebChatHandoff {
    pub target: Uuid,
    pub queued: bool,
}

pub trait HandoffStageHost: Send + Sync {
    fn terminal_target(&self, session_id: Uuid) -> BoxFut<'_, Result<HandoffTerminal, String>>;

    fn interrupt_observer_error(&self, session_id: Uuid, source: &str) -> Option<String>;

    /// Reconcile an expired session. A refusal is the activity error returned to the caller.
    fn revive_expired(&self, session_id: Uuid) -> BoxFut<'_, Result<(), Value>>;

    fn staging_closed(&self, machine_id: Uuid) -> bool;

    /// None means the in-process registry is unavailable.
    fn web_chat_target(&self, session_id: Uuid) -> Option<WebChatHandoff>;

    fn dispatch_web_chat<'a>(
        &'a self,
        target: Uuid,
        session_id: Uuid,
        attempt_id: &'a str,
        handoff_id: Uuid,
    ) -> BoxFut<'a, Result<Value, String>>;
}

pub async fn set_handoff(
    _pool: &Pool,
    _caller: Option<Uuid>,
    _payload: Value,
    _host: &dyn HandoffStageHost,
) -> Result<Value, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Handoff staging is unavailable",
    ))
}
