//! Shared WebSocket chat runtime state and its heartbeat claim.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Utc};
use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsConnectionId, WsHandlerError, WsSchedule,
};
use gobby_core::route_family::BoxFut;
use serde_json::Value;

const HEARTBEAT: &str = "heartbeat";
const CLAIMS: &[WsClaim] = &[WsClaim {
    message_type: HEARTBEAT,
    schedule: |_| WsSchedule::OnLoop,
}];

/// The stored identity and activity of an open web chat conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveConversation {
    pub project_id: String,
    pub session_id: String,
    pub last_activity: DateTime<Utc>,
}

#[derive(Default)]
struct ChatState {
    conversations: HashMap<String, LiveConversation>,
    connections: HashMap<WsConnectionId, String>,
}

/// Single owner of live conversations and per-connection chat bindings.
#[derive(Default)]
pub struct ChatRuntime {
    state: Mutex<ChatState>,
}

impl ChatRuntime {
    fn state(&self) -> MutexGuard<'_, ChatState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Store a conversation opened by the chat runtime.
    pub fn register_conversation(&self, id: String, conversation: LiveConversation) {
        self.state().conversations.insert(id, conversation);
    }

    pub fn conversation(&self, id: &str) -> Option<LiveConversation> {
        self.state().conversations.get(id).cloned()
    }

    /// Return the associated conversation and its project from the same state snapshot.
    pub fn connection_conversation(&self, connection: WsConnectionId) -> Option<(String, String)> {
        let state = self.state();
        let id = state.connections.get(&connection)?;
        let conversation = state.conversations.get(id)?;
        Some((id.clone(), conversation.project_id.clone()))
    }
}

impl WsClaimPort for ChatRuntime {
    fn claims(&self) -> &'static [WsClaim] {
        CLAIMS
    }

    fn handle<'a>(
        &'a self,
        _connection: &'a WsConnection,
        _message_type: &'static str,
        _frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async { Ok(()) })
    }
}
