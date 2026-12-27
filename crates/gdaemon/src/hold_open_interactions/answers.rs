//! The web chat's decision and reconnect hosts over the pending interaction store: each wraps
//! the chat runtime's own host and adds the tools the hook lane holds.
//!
//! Dormant: nothing builds either wrapper until the web chat hosts are activated.

use std::sync::{Arc, OnceLock};

use gobby_chat::ws_decisions::{DecisionError, DecisionHost, DecisionOutcome, DecisionRequest};
use gobby_chat::ws_reconnect::{ReconnectHost, ReconnectSnapshot};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::admission::Caller;
use gobby_core::route_family::BoxFut;

use super::startup::WebChatStart;

/// The process's web-chat start, filled once serve has composed it. The chat runtime and its
/// hosts are built first, because the start needs the runtime as its conversation lookup.
pub type StartSlot = Arc<OnceLock<Arc<WebChatStart>>>;

/// Answers a held tool from the web chat.
pub struct StoredDecisions {
    inner: Arc<dyn DecisionHost>,
    start: StartSlot,
}

impl StoredDecisions {
    pub fn new(inner: Arc<dyn DecisionHost>, start: StartSlot) -> Self {
        Self { inner, start }
    }
}

impl DecisionHost for StoredDecisions {
    fn resolve<'a>(
        &'a self,
        caller: &'a Caller,
        request: DecisionRequest<'a>,
    ) -> BoxFut<'a, Result<DecisionOutcome, DecisionError>> {
        self.inner.resolve(caller, request)
    }
}

/// Shows a held tool to a client that reconnects.
pub struct StoredReconnect {
    inner: Arc<dyn ReconnectHost>,
    start: StartSlot,
}

impl StoredReconnect {
    pub fn new(inner: Arc<dyn ReconnectHost>, start: StartSlot) -> Self {
        Self { inner, start }
    }
}

impl ReconnectHost for StoredReconnect {
    fn pending<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Option<ReconnectSnapshot>> {
        self.inner.pending(target)
    }
}
