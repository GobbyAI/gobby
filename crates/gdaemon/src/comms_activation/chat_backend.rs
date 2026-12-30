//! What a chat turn reads and shows while it answers a communications message
//! (`src/gobby/communications/chat_backend.py`). Dormant until the daemon runs the responder.

use std::convert::Infallible;
use std::time::Duration;

use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::responder::{PlatformError, ResponderContext};
use gobby_comms::store::{MessageQuery, StoreError};
use gobby_core::admission::py_strip;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

/// Telegram shows the typing state for five seconds.
const TYPING_REFRESH: Duration = Duration::from_secs(4);
const PASSIVE_MESSAGES: usize = 20;
const PASSIVE_CHARACTERS: usize = 8_000;
/// The stored rows read to find the passive messages.
const PASSIVE_SCAN: i64 = 50;
const OUTBOUND_SCAN: i64 = 20;

/// The communications calls of one chat turn (Python's `CommunicationsDeliveryManager`).
pub trait ChatComms: Send + Sync {
    /// Where the session is attached on the channel: `dm:<chat>`, `group:<chat>` or
    /// `topic:<chat>:<thread>`.
    fn attached_destination(
        &self,
        channel_id: Uuid,
        session_id: Uuid,
    ) -> BoxFut<'_, Result<Option<String>, StoreError>>;

    /// Sends and stores a reply. `metadata` names the chat and, in a topic, its thread.
    fn send_reply<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        content: &'a str,
        session_id: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), PlatformError>>;

    /// Shows once that the bot is typing in the message's conversation.
    fn send_typing<'a>(
        &'a self,
        context: &'a ResponderContext,
    ) -> BoxFut<'a, Result<(), PlatformError>>;

    /// The stored messages `query` selects, newest first.
    fn list_messages(
        &self,
        query: MessageQuery,
    ) -> BoxFut<'_, Result<Vec<CommsMessage>, StoreError>>;
}

/// Whether only the sender reads the conversation.
pub(super) fn is_private(context: &ResponderContext) -> bool {
    !context.is_group && context.message.platform_thread_id.is_none()
}

/// The text the agent gets for a message. In a group or topic it starts with what was written
/// there since the last message to the agent; in a private chat it names the sessions that
/// wrote there, whose ids a group must not learn from a reply.
pub async fn turn_content(
    comms: &dyn ChatComms,
    context: &ResponderContext,
) -> Result<String, StoreError> {
    let content = &context.message.content;
    if is_private(context) {
        let sessions = sessions_that_wrote_here(comms, context).await?;
        if sessions.is_empty() {
            return Ok(content.clone());
        }
        return Ok(format!(
            "Recent outbound messages in this conversation were sent from these sessions \
             (comms_messages.session_id): {}\n\n{content}",
            sessions.join(", ")
        ));
    }
    let passive = passive_lines(comms, context).await?;
    if passive.is_empty() {
        return Ok(content.clone());
    }
    Ok(format!(
        "Recent passive group context (oldest to newest):\n{}\n\n\
         Current wake message:\n{content}",
        passive.join("\n")
    ))
}

async fn passive_lines(
    comms: &dyn ChatComms,
    context: &ResponderContext,
) -> Result<Vec<String>, StoreError> {
    let current = &context.message;
    let Some(session_id) = current.session_id.filter(|_| context.is_group) else {
        return Ok(Vec::new());
    };
    let query = MessageQuery {
        channel_id: Some(context.channel.id),
        session_id: Some(session_id),
        direction: Some(Direction::Inbound),
        limit: PASSIVE_SCAN,
        offset: 0,
    };
    let mut lines: Vec<String> = Vec::new();
    let mut free = PASSIVE_CHARACTERS;
    for message in comms.list_messages(query).await? {
        let chat = &message.metadata_json["platform_channel_id"];
        let elsewhere = chat.as_str() != Some(context.conversation_id.as_str())
            || message.platform_thread_id != current.platform_thread_id;
        if message.id == current.id || elsewhere {
            continue;
        }
        if message.metadata_json["passive_context"] != true {
            break;
        }
        let content = py_strip(&message.content);
        if content.is_empty() {
            continue;
        }
        let mut line = format!("- {}: {content}", speaker(&message));
        // The line break before every line but the first counts too.
        let length = line.chars().count() + usize::from(!lines.is_empty());
        if length > free {
            if !lines.is_empty() {
                break;
            }
            line = line.chars().take(free).collect();
        }
        free = free.saturating_sub(length);
        lines.push(line);
        if lines.len() == PASSIVE_MESSAGES {
            break;
        }
    }
    lines.reverse();
    Ok(lines)
}

fn speaker(message: &CommsMessage) -> String {
    for key in ["external_username", "external_user_id"] {
        match &message.metadata_json[key] {
            Value::String(name) if !name.is_empty() => return name.clone(),
            Value::Number(id) if !id.is_f64() => return id.to_string(),
            _ => {}
        }
    }
    message
        .identity_id
        .map_or_else(|| "unknown".to_owned(), |id| id.to_string())
}

/// The latest first, each once.
async fn sessions_that_wrote_here(
    comms: &dyn ChatComms,
    context: &ResponderContext,
) -> Result<Vec<String>, StoreError> {
    let query = MessageQuery {
        channel_id: Some(context.channel.id),
        session_id: None,
        direction: Some(Direction::Outbound),
        limit: OUTBOUND_SCAN,
        offset: 0,
    };
    let mut sessions = Vec::new();
    for message in comms.list_messages(query).await? {
        let destination = ["platform_destination", "platform_channel_id"]
            .iter()
            .filter_map(|key| message.metadata_json[key].as_str())
            .find(|chat| !chat.is_empty());
        if destination != Some(context.conversation_id.as_str()) {
            continue;
        }
        if let Some(session) = message.session_id.map(|id| id.to_string())
            && !sessions.contains(&session)
        {
            sessions.push(session);
        }
    }
    Ok(sessions)
}

/// Runs `turn` and shows that the bot is typing until it ends. The first typing call that fails
/// is the last. Dropping the future stops both.
pub async fn while_typing<T>(
    comms: &dyn ChatComms,
    context: &ResponderContext,
    turn: impl Future<Output = T>,
) -> T {
    if context.channel.channel_type != "telegram" {
        return turn.await;
    }
    let typing = async {
        while comms.send_typing(context).await.is_ok() {
            tokio::time::sleep(TYPING_REFRESH).await;
        }
        std::future::pending::<Infallible>().await
    };
    tokio::select! {
        biased;
        never = typing => match never {},
        ended = turn => ended,
    }
}
