//! Daemon host for the dormant session observation and continuation claims.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_chat::resume_read::CurrentChatPolicy;
use gobby_chat::ws_observe::{
    CliMessage, CliReceipt, ContinueRequest, ContinuedSession, ObservationBinding, ObserveError,
    ObserveHost, ObservedSession,
};
use gobby_core::admission::Caller;
use gobby_core::family::websocket::WsConnectionId;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::SessionRow;
use serde_json::Value;
use uuid::Uuid;

use crate::websocket::broker::BroadcastBroker;

pub struct NativeObserve {
    _pool: Arc<Pool>,
    _machine_id: Uuid,
    _policy: Arc<CurrentChatPolicy>,
    _home: PathBuf,
    _terminal: Arc<dyn ObserveTerminal>,
    _broker: BroadcastBroker,
}

/// Terminal effects owned by the daemon's terminal and messaging services.
pub trait ObserveTerminal: Send + Sync {
    fn release<'a>(&'a self, source: &'a SessionRow) -> BoxFut<'a, Result<bool, ObserveError>>;

    fn deliver<'a>(
        &'a self,
        caller: &'a Caller,
        target: &'a SessionRow,
        message: CliMessage<'a>,
    ) -> BoxFut<'a, Result<CliReceipt, ObserveError>>;
}

impl NativeObserve {
    pub fn new(
        pool: Arc<Pool>,
        machine_id: Uuid,
        policy: Arc<CurrentChatPolicy>,
        home: PathBuf,
        terminal: Arc<dyn ObserveTerminal>,
        broker: BroadcastBroker,
    ) -> Self {
        Self {
            _pool: pool,
            _machine_id: machine_id,
            _policy: policy,
            _home: home,
            _terminal: terminal,
            _broker: broker,
        }
    }
}

#[cfg(test)]
#[path = "observe/tests.rs"]
mod tests;

fn unavailable() -> ObserveError {
    ObserveError {
        code: "ERROR",
        message: "Session observation unavailable".into(),
    }
}

impl ObserveHost for NativeObserve {
    fn session<'a>(
        &'a self,
        _caller: &'a Caller,
        _id: &'a str,
    ) -> BoxFut<'a, Result<Option<ObservedSession>, ObserveError>> {
        Box::pin(async { Ok(None) })
    }

    fn bind<'a>(
        &'a self,
        _caller: &'a Caller,
        _connection: WsConnectionId,
        _previous: Option<&'a ObservationBinding>,
        _next: Option<&'a ObservationBinding>,
    ) -> BoxFut<'a, Result<(), ObserveError>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn unbind_connection(&self, _connection: WsConnectionId) {}

    fn resume_blocked<'a>(
        &'a self,
        _caller: &'a Caller,
        _source_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, ObserveError>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn release_source<'a>(
        &'a self,
        _caller: &'a Caller,
        _source_id: &'a str,
    ) -> BoxFut<'a, Result<(), ObserveError>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn continue_session<'a>(
        &'a self,
        _caller: &'a Caller,
        _request: ContinueRequest<'a>,
    ) -> BoxFut<'a, Result<ContinuedSession, ObserveError>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn prepare_cli_attachments<'a>(
        &'a self,
        _caller: &'a Caller,
        _session_id: &'a str,
        _content: &'a str,
        _attachments: &'a [Value],
    ) -> BoxFut<'a, Result<String, ObserveError>> {
        Box::pin(async { Err(unavailable()) })
    }

    fn send_cli<'a>(
        &'a self,
        _caller: &'a Caller,
        _message: CliMessage<'a>,
    ) -> BoxFut<'a, Result<CliReceipt, ObserveError>> {
        Box::pin(async { Err(unavailable()) })
    }
}
