//! Daemon host for durable web-chat session creation.

use std::sync::Arc;

use gobby_chat::resume_read::CurrentChatPolicy;
use gobby_chat::session_create::{
    CreateError, Registration, RegistrationContext, SessionCreateHost,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::SessionRow;
use uuid::Uuid;

pub struct NativeSessionCreate {
    _pool: Arc<Pool>,
    _machine_id: Uuid,
    _policy: Arc<CurrentChatPolicy>,
}

impl NativeSessionCreate {
    pub fn new(pool: Arc<Pool>, machine_id: Uuid, policy: Arc<CurrentChatPolicy>) -> Self {
        Self {
            _pool: pool,
            _machine_id: machine_id,
            _policy: policy,
        }
    }
}

impl SessionCreateHost for NativeSessionCreate {
    fn resolve_project<'a>(
        &'a self,
        _cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, CreateError>> {
        Box::pin(async { Err(CreateError::Internal) })
    }

    fn registration_context(
        &self,
        _source: &str,
        _model: Option<&str>,
    ) -> Result<RegistrationContext, CreateError> {
        Err(CreateError::Internal)
    }

    fn register(&self, _input: Registration) -> BoxFut<'_, Result<SessionRow, CreateError>> {
        Box::pin(async { Err(CreateError::Internal) })
    }
}
