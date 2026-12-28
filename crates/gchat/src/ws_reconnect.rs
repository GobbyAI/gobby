//! Dormant welcome and pending-interaction reconnect ports.

use std::sync::Arc;

use gobby_core::admission::Caller;
use gobby_core::family::websocket::{WsConnection, WsConversationIds, WsFrame, WsHandlerError};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

use crate::{
    ws_heartbeat::{ChatRuntime, caller_permits},
    ws_turn::TurnIdentity,
};

/// Pending plan and its prompt options from the live chat session.
pub struct ReconnectPlan {
    pub content: String,
    pub allowed_prompts: Value,
    pub source: Option<String>,
    pub options: Vec<Value>,
}

/// A pending plan and interaction projection for one live conversation binding.
pub struct ReconnectSnapshot {
    pub target: TurnIdentity,
    pub plan: Option<ReconnectPlan>,
    pub interactions: Vec<Value>,
}

/// Supplies current pending data for the exact requested identity.
pub trait ReconnectHost: Send + Sync {
    fn pending<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Option<ReconnectSnapshot>>;
}

impl ChatRuntime {
    pub fn with_reconnect_host(mut self, host: Arc<dyn ReconnectHost>) -> Self {
        self.reconnect_host = Some(host);
        self
    }

    pub(crate) async fn rebroadcast_pending(
        &self,
        connection: &WsConnection,
    ) -> Result<(), WsHandlerError> {
        let Some(host) = &self.reconnect_host else {
            return Ok(());
        };
        // Confined connections receive neither a global welcome inventory nor replay.
        if matches!(connection.caller, Caller::BrowserConfined(_)) {
            return Ok(());
        }
        for conversation_id in self.conversation_ids() {
            let Some(live) = self.conversation(&conversation_id) else {
                continue;
            };
            if live.session_id.is_empty()
                || !caller_permits(
                    &connection.caller,
                    Some(&live.project_id),
                    Some(&live.session_id),
                )
            {
                continue;
            }
            let target = TurnIdentity {
                conversation_id,
                project_id: live.project_id,
                session_id: live.session_id,
            };
            let Some(snapshot) = host.pending(&target).await else {
                continue;
            };
            if snapshot.target != target {
                continue;
            }
            let plan = snapshot
                .plan
                .filter(|plan| !plan.content.is_empty())
                .map(|plan| plan_frame(&target.conversation_id, &plan));
            let interactions = snapshot
                .interactions
                .iter()
                .filter_map(|interaction| interaction_frame(&target.conversation_id, interaction));
            for frame in plan.into_iter().chain(interactions) {
                // The snapshot and each previous send can suspend while the binding changes.
                if !self
                    .conversation(&target.conversation_id)
                    .is_some_and(|live| {
                        live.project_id == target.project_id && live.session_id == target.session_id
                    })
                {
                    break;
                }
                connection
                    .sender
                    .send(WsFrame::Text(frame.to_string()))
                    .await
                    .map_err(|_| WsHandlerError)?;
            }
        }
        Ok(())
    }
}

impl WsConversationIds for ChatRuntime {
    fn conversation_ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.state().conversations.keys().cloned().collect();
        ids.sort_unstable();
        ids
    }
}

pub(crate) fn plan_frame(conversation_id: &str, plan: &ReconnectPlan) -> Value {
    let options = if plan
        .source
        .as_deref()
        .is_some_and(|source| !source.is_empty())
    {
        plan.options.as_slice()
    } else {
        &[]
    };
    json!({
        "type": "plan_pending_approval",
        "conversation_id": conversation_id,
        "plan_content": plan.content,
        "allowed_prompts": plan.allowed_prompts,
        "source": plan.source,
        "options": options,
    })
}

fn interaction_frame(conversation_id: &str, interaction: &Value) -> Option<Value> {
    let id = interaction.get("interaction_id")?.as_str()?;
    if id.is_empty() {
        return None;
    }
    let kind = if interaction["kind"] == "tool" {
        "tool_status"
    } else {
        "pending_interaction"
    };
    let empty_arguments = json!({});
    Some(json!({
        "type": kind,
        "conversation_id": conversation_id,
        "interaction": interaction,
        "message_id": format!("pending-interaction-{id}"),
        "tool_call_id": id,
        "status": "pending_approval",
        "tool_name": interaction["tool_name"],
        "arguments": interaction.get("arguments").unwrap_or(&empty_arguments),
    }))
}
