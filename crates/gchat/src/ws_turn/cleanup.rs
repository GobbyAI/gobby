//! Clearing or deleting a WebSocket chat conversation.

use std::sync::Arc;

use gobby_core::family::websocket::{WsConnection, WsHandlerError};
use serde_json::{Value, json};

use crate::lifecycle::LifecycleEvent;
use crate::ws_config::ConfigTarget;
use crate::ws_heartbeat::{ChatRuntime, caller_permits};

use super::{TurnEnd, TurnHost, error, field, permits, selectors_match, send};

impl ChatRuntime {
    pub(super) async fn clean_turn(
        &self,
        connection: &WsConnection,
        host: &Arc<dyn TurnHost>,
        frame: &Value,
        reason: TurnEnd,
    ) -> Result<(), WsHandlerError> {
        let Some(id) = field(frame, "conversation_id") else {
            return Ok(());
        };
        let lock = self.configuration_lock(&ConfigTarget::Conversation(id.to_owned()));
        let guard = lock.lock_owned().await;
        let session = field(frame, "session_id");
        let target = match self.live_target(id) {
            Some(target) => Some(target),
            None => match host.resolve(id, session).await {
                Ok(target) => target,
                Err(_) => {
                    return error(
                        connection.sender.as_ref(),
                        field(frame, "request_id").unwrap_or_default(),
                        "Chat target is unavailable",
                    )
                    .await;
                }
            },
        };
        // A reset's queued Plan belongs to the old row. Teardown discards it
        // only for a caller authorized for that row as well as the resolved one.
        let pending_authorized = match self
            .pending_configuration(id)
            .and_then(|pending| pending.reset_plan_target)
        {
            Some(original) => caller_permits(
                &connection.caller,
                Some(&original.project_id),
                Some(&original.session_id),
            ),
            None => self.pending_target_matches(id, target.as_ref()),
        };
        let authorized = pending_authorized
            && match &target {
                Some(target) => {
                    permits(connection, frame, id, target) && self.active_target_matches(target)
                }
                None => {
                    session.is_none()
                        && selectors_match(frame, None, None)
                        && caller_permits(&connection.caller, None, None)
                }
            };
        let sender = connection.sender.as_ref();
        let request_id = field(frame, "request_id").unwrap_or_default();
        if !authorized {
            return error(sender, request_id, "Chat target is unavailable").await;
        }
        let runtime = self.teardown_handle();
        let host = host.clone();
        let conversation = id.to_owned();
        let task = tokio::spawn(async move {
            let _guard = guard;
            if let Some(target) = target {
                // SessionEnd runs before teardown (Python session_lifecycle.py:134, :180).
                runtime
                    .notify_lifecycle(&target, LifecycleEvent::SessionEnd, json!({}))
                    .await;
                runtime.interrupt(&target).await?;
                host.end(&target, reason)
                    .await
                    .inspect_err(|_| tracing::warn!("Chat teardown failed"))?;
            }
            let id = &conversation;
            let mut state = runtime.state();
            state.conversations.remove(id);
            state.forget_voice_admissions_for(id);
            state.retirement_events.remove(id);
            state.provider_modes.remove(id);
            state.tool_contexts.remove(id);
            state.pending_configuration.remove(id);
            state.continuation_sources.remove(id);
            state.clear_continuation_context(id);
            state.unsettled_modes.remove(id);
            state
                .connections
                .retain(|_, binding| binding.conversation_id != *id);
            if state.web_conversations.remove(id)
                && state.web_conversations.is_empty()
                && let Some(speech) = &runtime.speech
            {
                speech.last_web_chat_released();
            }
            Ok::<_, String>(())
        });
        if let Err(message) = task
            .await
            .unwrap_or_else(|_| Err("Chat target is unavailable".into()))
        {
            return error(sender, request_id, &message).await;
        }
        let kind = if reason == TurnEnd::Delete {
            "chat_deleted"
        } else {
            "chat_cleared"
        };
        send(sender, json!({"type": kind, "conversation_id": id})).await
    }
}
