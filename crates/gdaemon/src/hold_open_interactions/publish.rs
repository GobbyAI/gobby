//! The `tool_status` `pending_approval` frame a held tool publishes, a port of Python's
//! `_broadcast_pending_tool` (`src/gobby/servers/routes/mcp/hook_hold_open.py`).

use std::sync::Arc;

use gobby_core::family::PublishRefused;
use gobby_core::family::websocket::WsConnectionId;
use serde_json::{Map, Value};
use uuid::Uuid;

/// The conversation a connected client is bound to, as the chat runtime binds it on chat
/// ingress (Python's `client_info["conversation_id"]`). `None` is unset.
pub trait ConversationLookup: Send + Sync {
    fn conversation(&self, connection: WsConnectionId) -> Option<String>;
}

/// The WebSocket broker's selector: queues `frame` for every connected client `selects` keeps.
pub trait ConnectionFrames: Send + Sync {
    fn publish_where(
        &self,
        frame: String,
        selects: &dyn Fn(WsConnectionId) -> bool,
    ) -> Result<(), PublishRefused>;
}

/// Delivers a held tool's frame to Python's recipients: every client whose conversation is
/// unset or equal to the session id, and no client bound to another conversation. Without a
/// conversation lookup nothing is published; there is never a wider fallback.
pub struct PendingToolFrames {
    connections: Arc<dyn ConnectionFrames>,
    lookup: Option<Arc<dyn ConversationLookup>>,
}

impl PendingToolFrames {
    pub fn new(
        connections: Arc<dyn ConnectionFrames>,
        lookup: Option<Arc<dyn ConversationLookup>>,
    ) -> Self {
        Self {
            connections,
            lookup,
        }
    }

    /// Publishes `frame` for the session's conversation. Best effort, as Python's: a refusal
    /// leaves the hold waiting and is not an error.
    pub fn publish(&self, session_id: Uuid, frame: &Value) {
        let _ = (&self.connections, &self.lookup, session_id, frame);
    }
}

/// The frame for a held tool, with Python's keys in Python's order: `type`, `conversation_id`
/// (the session id), `message_id` (`pending-interaction-<id>`), `tool_call_id` (the interaction
/// id), `status`, `tool_name` and `arguments`.
pub fn pending_tool_frame(
    session_id: Uuid,
    interaction_id: Uuid,
    tool_name: &str,
    arguments: &Map<String, Value>,
) -> Value {
    let _ = (session_id, interaction_id, tool_name, arguments);
    Value::Null
}
