//! Dormant welcome and pending-interaction reconnect ports.

use std::sync::Arc;

use gobby_core::family::websocket::{WsConnection, WsConversationIds, WsHandlerError};
use gobby_core::route_family::BoxFut;
use serde_json::Value;

use crate::{ws_heartbeat::ChatRuntime, ws_turn::TurnIdentity};

pub struct ReconnectPlan {
    pub content: String,
    pub allowed_prompts: Value,
    pub source: Option<String>,
    pub options: Vec<Value>,
}

pub struct ReconnectSnapshot {
    pub target: TurnIdentity,
    pub plan: Option<ReconnectPlan>,
    pub interactions: Vec<Value>,
}

pub trait ReconnectHost: Send + Sync {
    fn pending<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Option<ReconnectSnapshot>>;
}

impl ChatRuntime {
    pub fn with_reconnect_host(self, _host: Arc<dyn ReconnectHost>) -> Self {
        self
    }

    pub(crate) async fn rebroadcast_pending(
        &self,
        _connection: &WsConnection,
    ) -> Result<(), WsHandlerError> {
        Ok(())
    }
}

impl WsConversationIds for ChatRuntime {
    fn conversation_ids(&self) -> Vec<String> {
        Vec::new()
    }
}
