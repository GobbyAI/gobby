use serde_json::{Value, json};
use uuid::Uuid;

use super::HubInboundSink;
use crate::model::{ChannelConfig, CommsMessage, Direction};
use crate::polling::SinkError;
use crate::telegram_formatting::py_strip;

pub(super) fn conversation_key(metadata: &Value) -> Result<Option<String>, &'static str> {
    let group = matches!(
        metadata.get("conversation_type").and_then(Value::as_str),
        Some("group" | "supergroup")
    );
    let thread = metadata
        .get("message_thread_id")
        .filter(|value| !value.is_null());
    let Some(chat) = metadata.get("chat_id").and_then(key_part) else {
        return if group || thread.is_some() {
            Err("Scoped communications message is missing chat_id")
        } else {
            Ok(None)
        };
    };
    if chat.is_empty() {
        return Err("Scoped communications message is missing chat_id");
    }
    if let Some(thread) = thread {
        let thread = key_part(thread)
            .filter(|value| !value.is_empty())
            .ok_or("Topic communications message has invalid message_thread_id")?;
        return Ok(Some(format!("topic:{chat}:{thread}")));
    }
    Ok(group.then(|| format!("group:{chat}")))
}

fn key_part(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(py_strip(value).to_owned()),
        Value::Number(value) if value.is_i64() || value.is_u64() => Some(value.to_string()),
        _ => None,
    }
}

impl HubInboundSink {
    pub(super) async fn route(
        &self,
        channel: &ChannelConfig,
        row: &mut CommsMessage,
        destination: &str,
        conversation: Option<&str>,
    ) -> Result<(), SinkError> {
        if row.content_type == "callback" {
            if let Some(session) = row
                .metadata_json
                .get("callback_session_id")
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
            {
                row.session_id = Some(session);
                row.metadata_json["session_route"] = json!("callback");
            }
            return Ok(());
        }
        if channel.channel_type != "telegram" || destination.is_empty() {
            return Ok(());
        }
        if let Some(reply) = row
            .metadata_json
            .get("reply_to_message_id")
            .and_then(Value::as_str)
            .filter(|reply| !reply.is_empty())
            && let Some(source) = self
                .comms
                .outbound_reply(&channel.name, destination, reply)
                .await?
            && source.channel_id == channel.id
            && source.direction == Direction::Outbound
            && let Some(session) = source.session_id
            && self.session_is_live(session).await?
        {
            row.session_id = Some(session);
            row.metadata_json["session_route"] = json!("reply");
            return Ok(());
        }
        let dm;
        let conversation = match conversation {
            Some(conversation) => conversation,
            None => {
                dm = format!("dm:{destination}");
                &dm
            }
        };
        if let Some(session) = self
            .comms
            .attached_session(channel.id, conversation)
            .await?
        {
            row.session_id = Some(session);
            row.metadata_json["session_route"] = json!("attached");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::conversation_key;

    #[test]
    fn conversation_keys_match_the_python_oracle() {
        for (metadata, expected) in [
            (json!({"conversation_type": "private"}), None),
            (json!({"conversation_type": "private", "chat_id": 42}), None),
            (
                json!({"conversation_type": "group", "chat_id": -42}),
                Some("group:-42"),
            ),
            (
                json!({"conversation_type": "supergroup", "chat_id": " -42 ", "message_thread_id": 7}),
                Some("topic:-42:7"),
            ),
        ] {
            assert_eq!(
                conversation_key(&metadata)
                    .expect("normalize conversation key")
                    .as_deref(),
                expected
            );
        }
        for (metadata, expected) in [
            (
                json!({"conversation_type": "group"}),
                "Scoped communications message is missing chat_id",
            ),
            (
                json!({"conversation_type": "group", "chat_id": true}),
                "Scoped communications message is missing chat_id",
            ),
            (
                json!({"conversation_type": "group", "chat_id": "-42", "message_thread_id": []}),
                "Topic communications message has invalid message_thread_id",
            ),
        ] {
            assert_eq!(conversation_key(&metadata), Err(expected));
        }
    }
}
