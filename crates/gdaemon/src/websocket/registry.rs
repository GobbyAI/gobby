//! Native family WebSocket claim lookup.

use std::collections::hash_map::{Entry, HashMap};
use std::sync::Arc;

use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConversationIds, WsFamilyPorts, WsLifecyclePort,
};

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
#[derive(Default)]
pub struct WsRegistry {
    claims: HashMap<&'static str, Option<RegisteredClaim>>,
    lifecycle: Vec<Arc<dyn WsLifecyclePort>>,
    conversations: Option<Arc<dyn WsConversationIds>>,
}

impl WsRegistry {
    pub(crate) fn new(families: impl IntoIterator<Item = (&'static str, WsFamilyPorts)>) -> Self {
        let mut registry = Self::default();
        let mut ambiguous_conversations = false;
        for (family, ports) in families {
            if let Some(port) = ports.claims {
                for claim in port.claims() {
                    let key = claim.message_type;
                    match registry.claims.entry(key) {
                        Entry::Vacant(slot)
                            if !matches!(key, "subscribe" | "unsubscribe" | "ping") =>
                        {
                            slot.insert(Some(RegisteredClaim {
                                family,
                                port: Arc::clone(&port),
                                claim,
                            }));
                        }
                        slot => {
                            tracing::warn!(
                                family,
                                message_type = key,
                                "WebSocket claim is reserved or duplicated"
                            );
                            slot.insert_entry(None);
                        }
                    }
                }
            }
            registry.lifecycle.extend(ports.lifecycle);
            if let Some(source) = ports.conversation_ids {
                ambiguous_conversations |= registry.conversations.replace(source).is_some();
            }
        }
        if ambiguous_conversations {
            tracing::warn!("multiple Native WebSocket conversation sources");
            registry.conversations = None;
        }
        registry
    }

    /// Resolves an exact application message type. Invalid ownership stays uncallable.
    pub fn lookup(&self, message_type: &str) -> ClaimMatch<'_> {
        match self.claims.get(message_type) {
            None => ClaimMatch::Unclaimed,
            Some(None) => ClaimMatch::Conflict,
            Some(Some(claim)) => ClaimMatch::Claimed(claim),
        }
    }

    /// Callbacks in family registration order.
    pub fn lifecycle(&self) -> &[Arc<dyn WsLifecyclePort>] {
        &self.lifecycle
    }

    /// The active conversation IDs from the sole selected source, if any.
    pub fn conversation_ids(&self) -> Vec<String> {
        self.conversations
            .as_ref()
            .map_or_else(Vec::new, |source| source.conversation_ids())
    }
}
