//! Native family WebSocket claim lookup.

use std::sync::Arc;

use gobby_core::family::websocket::{WsClaim, WsClaimPort, WsLifecyclePort};

/// The family supplying a handler and its message descriptor.
pub struct RegisteredClaim {
    pub family: &'static str,
    pub port: Arc<dyn WsClaimPort>,
    pub claim: &'static WsClaim,
}

/// The outcome of looking up a message type.
pub enum ClaimMatch<'a> {
    Unclaimed,
    Conflict,
    Claimed(&'a RegisteredClaim),
}

/// The selected ports for a listener.
pub struct WsRegistry;

impl WsRegistry {
    pub fn lookup(&self, _message_type: &str) -> ClaimMatch<'_> {
        ClaimMatch::Unclaimed
    }

    pub fn lifecycle(&self) -> &[Arc<dyn WsLifecyclePort>] {
        &[]
    }

    pub fn conversation_ids(&self) -> Vec<String> {
        Vec::new()
    }
}
