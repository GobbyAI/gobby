//! Normalizes Slack Events API bytes after verification by webhook ingress.

use serde_json::{Map, Value, json};

use crate::adapter::{AdapterError, InboundMessage, PlatformIdentity};

pub(super) fn decode(
    payload: &[u8],
    bot_user_id: Option<&str>,
) -> Result<Vec<InboundMessage>, AdapterError> {
    let envelope: Map<String, Value> =
        serde_json::from_slice(payload).map_err(|_| AdapterError::Malformed)?;
    let row = match field(&envelope, "type") {
        Some("url_verification") => Some(challenge(&envelope)),
        Some("event_callback") => {
            envelope
                .get("event")
                .and_then(Value::as_object)
                .and_then(|event| match field(event, "type") {
                    Some("message") => message(&envelope, event, bot_user_id),
                    Some("reaction_added") => reaction(&envelope, event, bot_user_id),
                    _ => None,
                })
        }
        _ => None,
    };
    Ok(row.into_iter().collect())
}

fn field<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key)?.as_str().filter(|value| !value.is_empty())
}

fn challenge(envelope: &Map<String, Value>) -> InboundMessage {
    InboundMessage {
        content: field(envelope, "challenge").unwrap_or_default().to_owned(),
        content_type: "url_verification".to_owned(),
        platform_message_id: None,
        platform_thread_id: None,
        platform_destination: String::new(),
        sender: None,
        attachments: Vec::new(),
        metadata: Map::new(),
    }
}

fn message(
    envelope: &Map<String, Value>,
    event: &Map<String, Value>,
    bot_user_id: Option<&str>,
) -> Option<InboundMessage> {
    if ["bot_id", "subtype"].iter().any(|key| {
        event
            .get(*key)
            .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
    }) {
        return None;
    }
    let content = field(event, "text")?;
    let user = field(event, "user")?;
    let channel = field(event, "channel")?;
    let timestamp = field(event, "ts");
    let thread_timestamp = field(event, "thread_ts");
    let sender = identity(event, user);
    let mut metadata = provider_metadata(envelope, event, "message", channel, &sender);
    metadata.insert("text".to_owned(), Value::from(content));
    metadata.insert("channel".to_owned(), Value::from(channel));
    if bot_user_id.is_some_and(|id| mentions_bot(event, id)) {
        metadata.insert("mentioned".to_owned(), Value::Bool(true));
    }
    if let Some(timestamp) = timestamp {
        metadata.insert("ts".to_owned(), Value::from(timestamp));
    }
    if let Some(thread_timestamp) = thread_timestamp {
        metadata.insert("thread_ts".to_owned(), Value::from(thread_timestamp));
    }
    Some(InboundMessage {
        content: content.to_owned(),
        content_type: "text".to_owned(),
        platform_message_id: timestamp.map(str::to_owned),
        platform_thread_id: thread_timestamp.map(str::to_owned),
        platform_destination: channel.to_owned(),
        sender: Some(sender),
        attachments: Vec::new(),
        metadata,
    })
}

fn elements(container: &Value) -> impl Iterator<Item = &Value> {
    container["elements"].as_array().into_iter().flatten()
}

/// Slack's rich text lists contain sections. Other supported containers hold inline elements.
fn mentions_bot(event: &Map<String, Value>, bot_user_id: &str) -> bool {
    let mentions = |container: &Value| {
        elements(container).any(|element| {
            element["type"] == "user" && element["user_id"].as_str() == Some(bot_user_id)
        })
    };
    event
        .get("blocks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "rich_text")
        .flat_map(elements)
        .any(|container| match container["type"].as_str() {
            Some("rich_text_section" | "rich_text_quote" | "rich_text_preformatted") => {
                mentions(container)
            }
            Some("rich_text_list") => elements(container)
                .filter(|section| section["type"] == "rich_text_section")
                .any(mentions),
            _ => false,
        })
}

fn reaction(
    envelope: &Map<String, Value>,
    event: &Map<String, Value>,
    bot_user_id: Option<&str>,
) -> Option<InboundMessage> {
    let user = field(event, "user")?;
    let item = event.get("item")?.as_object()?;
    if Some(user) == bot_user_id || field(item, "type") != Some("message") {
        return None;
    }
    let reaction = field(event, "reaction")?;
    let channel = field(item, "channel")?;
    let timestamp = field(item, "ts")?;
    let message_id = match field(envelope, "event_id") {
        Some(event_id) => format!("reaction-event:added:{event_id}"),
        None => format!("reaction:added:{channel}:{timestamp}:{user}:{reaction}"),
    };
    let sender = identity(event, user);
    let mut metadata = provider_metadata(envelope, event, "reaction_added", channel, &sender);
    metadata.insert("reaction".to_owned(), Value::from(reaction));
    metadata.insert(
        "item".to_owned(),
        json!({"type": "message", "channel": channel, "ts": timestamp}),
    );
    metadata.insert(
        "reaction_target_message_id".to_owned(),
        Value::from(timestamp),
    );
    metadata.insert("reaction_action".to_owned(), Value::from("added"));
    Some(InboundMessage {
        content: reaction.to_owned(),
        content_type: "reaction".to_owned(),
        platform_message_id: Some(message_id),
        platform_thread_id: None,
        platform_destination: channel.to_owned(),
        sender: Some(sender),
        attachments: Vec::new(),
        metadata,
    })
}

fn identity(event: &Map<String, Value>, user: &str) -> PlatformIdentity {
    let display_name = field(event, "username")
        .or_else(|| field(event, "user_name"))
        .unwrap_or(user);
    PlatformIdentity {
        platform_user_id: user.to_owned(),
        display_name: Some(display_name.to_owned()),
    }
}

fn provider_metadata(
    envelope: &Map<String, Value>,
    event: &Map<String, Value>,
    event_type: &str,
    channel: &str,
    sender: &PlatformIdentity,
) -> Map<String, Value> {
    let mut metadata = Map::from_iter([
        ("type".to_owned(), Value::from(event_type)),
        (
            "user".to_owned(),
            Value::from(sender.platform_user_id.as_str()),
        ),
        ("platform_channel_id".to_owned(), Value::from(channel)),
        (
            "external_user_id".to_owned(),
            Value::from(sender.platform_user_id.as_str()),
        ),
        (
            "external_username".to_owned(),
            Value::from(
                sender
                    .display_name
                    .as_deref()
                    .unwrap_or(&sender.platform_user_id),
            ),
        ),
    ]);
    // Webhook ingress checks installation claims against the active channel before dispatch.
    for (source, key) in [
        (event, "channel_type"),
        (envelope, "team_id"),
        (envelope, "api_app_id"),
    ] {
        if let Some(value) = field(source, key) {
            metadata.insert(key.to_owned(), Value::from(value));
        }
    }
    metadata
}
