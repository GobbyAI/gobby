//! Which messages the responder looks at, and whom a channel's policy admits.

use serde_json::Value;

use super::ResponderContext;
use crate::adapter::InboundMessage;
use crate::inbound_access::{allowed_senders, evaluate_group_message, is_operator_dm};
use crate::model::{ChannelConfig, CommsMessage};
use crate::telegram_formatting::py_strip;

/// Which side delivers an answer; `None` for an ordinary message.
pub(super) fn answer_delivery(message: &CommsMessage) -> Option<&str> {
    message
        .metadata_json
        .get("answer_delivery")
        .and_then(Value::as_str)
}

/// Whether the responder never looks at this message, whatever its channel allows.
pub(super) fn is_ignored(message: &CommsMessage) -> bool {
    message.content_type == "reaction"
        || answer_delivery(message) == Some("mailbox")
        || py_strip(&message.content).is_empty()
}

/// Applies the channel's access policy.
pub(super) fn admitted(channel: ChannelConfig, message: &CommsMessage) -> Option<ResponderContext> {
    let metadata = message.metadata_json.as_object().cloned();
    // The access checks read the platform's form of a message. Its sender is in the metadata.
    let inbound = InboundMessage {
        content: String::new(),
        content_type: message.content_type.clone(),
        platform_message_id: None,
        platform_thread_id: None,
        platform_destination: String::new(),
        sender: None,
        attachments: Vec::new(),
        metadata: metadata.unwrap_or_default(),
    };
    if is_operator_dm(&channel, &inbound) {
        return None;
    }
    let settings = channel.config_json.get("responder")?.as_object()?;
    if settings.get("enabled") != Some(&Value::Bool(true)) {
        return None;
    }
    let decision = evaluate_group_message(&channel.config_json, &inbound);
    let sender_id = decision.sender_id?;
    let admits = if decision.is_group {
        decision.authorized && decision.should_respond
    } else {
        let allowed = allowed_senders(&channel.config_json);
        allowed.contains(&sender_id) || allowed.contains("*")
    };
    if !admits {
        tracing::debug!(
            message = %message.id, reason = %decision.reason, "the channel's policy refused a message"
        );
        return None;
    }
    let mut responder_config = settings.clone();
    if let Some(own) = decision.group_config.get("responder") {
        responder_config.extend(own.as_object().cloned().unwrap_or_default());
    }
    Some(ResponderContext {
        conversation_id: decision
            .conversation_id
            .unwrap_or_else(|| message.session_id.unwrap_or(message.id).to_string()),
        sender_id,
        is_group: decision.is_group,
        responder_config,
        message: message.clone(),
        channel,
    })
}
