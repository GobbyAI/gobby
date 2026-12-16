//! Shared WebSocket chat runtime state and its heartbeat claim.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Utc};
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaim, WsClaimPort, WsConnection, WsConnectionId, WsDisconnectReason, WsHandlerError,
    WsLifecyclePort, WsSchedule,
};
use gobby_core::route_family::BoxFut;
use serde_json::Value;

use crate::ws_config::config_claim;

const HEARTBEAT: &str = "heartbeat";
const CLAIMS: &[WsClaim] = &[
    WsClaim {
        message_type: HEARTBEAT,
        schedule: |_| WsSchedule::OnLoop,
    },
    config_claim("set_agent"),
    config_claim("set_mode"),
    config_claim("set_project"),
    config_claim("set_provider"),
    config_claim("set_worktree"),
];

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

    /// Store a newly opened conversation without replacing an existing binding.
    pub fn register_conversation(&self, id: String, conversation: LiveConversation) {
        self.state().conversations.entry(id).or_insert(conversation);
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

    fn refresh_activity(&self, connection: &WsConnection, id: &str) {
        let mut state = self.state();
        let Some(conversation) = state.conversations.get_mut(id) else {
            return;
        };
        let permitted = match &connection.caller {
            Caller::BrowserConfined(scope) => {
                scope.project_id == conversation.project_id
                    && scope
                        .session_id
                        .as_deref()
                        .is_none_or(|session_id| session_id == conversation.session_id)
            }
            Caller::Agent(scope) => {
                scope.project_id == conversation.project_id
                    && scope.session_id == conversation.session_id
            }
            Caller::ApiKey { .. } | Caller::Browser { .. } | Caller::BreakGlass => true,
            _ => false,
        };
        if !permitted {
            return;
        }
        conversation.last_activity = Utc::now();
        state.connections.insert(connection.id, id.to_owned());
    }
}

impl WsClaimPort for ChatRuntime {
    fn claims(&self) -> &'static [WsClaim] {
        CLAIMS
    }

    fn handle<'a>(
        &'a self,
        connection: &'a WsConnection,
        message_type: &'static str,
        frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            if message_type == HEARTBEAT
                && let Some(id) = frame.get("conversation_id").and_then(Value::as_str)
            {
                self.refresh_activity(connection, id);
            }
            Ok(())
        })
    }
}

impl WsLifecyclePort for ChatRuntime {
    fn disconnected<'a>(
        &'a self,
        connection: &'a WsConnection,
        _reason: WsDisconnectReason,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            self.state().connections.remove(&connection.id);
            Ok(())
        })
    }
}
