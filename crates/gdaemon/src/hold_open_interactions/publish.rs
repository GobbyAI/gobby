//! The `tool_status` `pending_approval` frame a held tool publishes, a port of Python's
//! `_broadcast_pending_tool` (`src/gobby/servers/routes/mcp/hook_hold_open.py`).

use std::sync::Arc;

use gobby_core::family::PublishRefused;
use gobby_core::family::websocket::WsConnectionId;
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// What the chat runtime knows of a connected client.
pub trait ConversationLookup: Send + Sync {
    /// The conversation the client is bound to, as the runtime binds it on chat ingress
    /// (Python's `client_info["conversation_id"]`). `None` is unset.
    fn conversation(&self, connection: WsConnectionId) -> Option<String>;

    /// Whether the runtime knows the client's caller. The broker can send to a client shortly
    /// before that.
    fn knows(&self, connection: WsConnectionId) -> bool;
}

/// The web chat runtime's per-connection binding, whatever its project (B1: an empty
/// conversation is `Some("")`, never `None`).
impl ConversationLookup for gobby_chat::ws_heartbeat::ChatRuntime {
    fn conversation(&self, connection: WsConnectionId) -> Option<String> {
        self.connection_conversation_id(connection)
    }

    fn knows(&self, connection: WsConnectionId) -> bool {
        self.connection_known(connection)
    }
}

/// The WebSocket broker's selector: queues `frame` for every connected client `selects` keeps.
pub trait ConnectionFrames: Send + Sync {
    fn publish_where(
        &self,
        frame: String,
        selects: &dyn Fn(WsConnectionId) -> bool,
    ) -> Result<(), PublishRefused>;
}

/// Delivers a held tool's frame to every client whose conversation is unset or equal to the
/// session id, whether or not the client may answer, as Python does. A client the runtime does
/// not know yet gets nothing, because a confined one would look unbound. Without a conversation
/// lookup nothing is published; there is never a wider fallback.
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
        let Some(lookup) = &self.lookup else {
            return;
        };
        let session = session_id.to_string();
        let selects = |connection: WsConnectionId| {
            lookup.knows(connection)
                && lookup
                    .conversation(connection)
                    .is_none_or(|conversation| conversation == session)
        };
        // Best effort, as Python's per-client send: a refusal is dropped and never retried.
        let _ = self.connections.publish_where(frame.to_string(), &selects);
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
    json!({
        "type": "tool_status",
        "conversation_id": session_id.to_string(),
        "message_id": format!("pending-interaction-{interaction_id}"),
        "tool_call_id": interaction_id.to_string(),
        "status": "pending_approval",
        "tool_name": tool_name,
        "arguments": arguments,
    })
}
