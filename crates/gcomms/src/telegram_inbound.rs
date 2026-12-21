//! Inbound Telegram update normalization, a port of
//! `src/gobby/communications/adapters/telegram_inbound.py`. Nothing calls it yet.

use gobby_core::invisible_unicode::strip_invisible_unicode;
use gobby_core::json::python_float_repr;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::adapter::{InboundAttachment, InboundMessage, PlatformIdentity};
use crate::telegram_callbacks::{TelegramCallbackRegistry, telegram_callback_message};
use crate::telegram_formatting::py_strip;
use crate::telegram_stickers::{file_size, non_empty, telegram_sticker, unique_id};

/// Content kinds an unsupported message is recorded under, in this order.
const CONTENT_KINDS: [&str; 16] = [
    "photo",
    "document",
    "voice",
    "video",
    "animation",
    "audio",
    "video_note",
    "sticker",
    "location",
    "venue",
    "contact",
    "poll",
    "dice",
    "game",
    "story",
    "invoice",
];

/// Where an update names itself, a message, a chat, a topic or a sender.
const UPDATE_IDS: [&str; 15] = [
    "/update_id",
    "/message_reaction/message_id",
    "/message_reaction/chat/id",
    "/message_reaction/user/id",
    "/message_reaction/actor_chat/id",
    "/message_reaction_count/message_id",
    "/message_reaction_count/chat/id",
    "/callback_query/from/id",
    "/callback_query/message/message_id",
    "/callback_query/message/chat/id",
    "/callback_query/message/message_thread_id",
    "/message/message_id",
    "/message/chat/id",
    "/message/message_thread_id",
    "/message/from/id",
];

/// The bot's own account, for spotting messages addressed to it.
#[derive(Debug, Clone, Copy, Default)]
pub struct TelegramBot<'a> {
    pub username: Option<&'a str>,
    pub user_id: Option<&'a str>,
}

/// Normalize the body of a Telegram webhook; a body that is not JSON holds no message.
pub fn parse_telegram_webhook(
    body: &[u8],
    bot: TelegramBot<'_>,
    callbacks: &mut TelegramCallbackRegistry,
) -> Option<InboundMessage> {
    parse_telegram_update(&serde_json::from_slice(body).ok()?, bot, callbacks)
}

/// Normalize one Telegram update. An update holds at most one message, and one whose IDs
/// are too large to hold exactly holds none.
pub fn parse_telegram_update(
    payload: &Value,
    bot: TelegramBot<'_>,
    callbacks: &mut TelegramCallbackRegistry,
) -> Option<InboundMessage> {
    if !valid_update_ids(payload) {
        return None;
    }
    reaction_message(payload)
        .or_else(|| reaction_count_message(payload))
        .or_else(|| telegram_callback_message(payload, callbacks))
        .or_else(|| content_message(payload, bot))
}

pub(crate) fn valid_update_ids(payload: &Value) -> bool {
    !UPDATE_IDS.iter().any(|id| inexact(payload.pointer(id)))
}

fn content_message(payload: &Value, bot: TelegramBot<'_>) -> Option<InboundMessage> {
    let message = payload.get("message")?.as_object()?;
    let field = |key| message.get(key).and_then(Value::as_str).unwrap_or_default();
    let mut text = field("text").to_owned();
    let mut caption = field("caption").to_owned();
    let update = &payload["message"];
    let sticker = telegram_sticker(update);
    let file = if sticker.is_none() {
        media_file(message)
    } else {
        None
    };

    let chat = message.get("chat");
    let chat_id = chat
        .and_then(|chat| identifier(chat.get("id")))
        .unwrap_or_default();
    let conversation_type = conversation_type(chat);
    // Direct operator messages are trusted; forwarded content and group messages are not.
    if conversation_type != "private" || message.get("forward_origin").is_some_and(truthy) {
        let had_text = !text.is_empty();
        let (clean_text, mut removed) = strip_invisible_unicode(&text);
        let (clean_caption, caption_removed) = strip_invisible_unicode(&caption);
        removed.add(caption_removed);
        (text, caption) = (clean_text, clean_caption);
        if removed.total() > 0 {
            tracing::info!(
                tags = removed.tags,
                zero_width = removed.zero_width,
                bidi = removed.bidi,
                controls = removed.controls,
                "removed invisible Unicode from untrusted Telegram text"
            );
        }
        if had_text && text.is_empty() && file.is_none() && sticker.is_none() {
            // Invisible-only text from an untrusted source is discarded by policy.
            return None;
        }
    }
    let unsupported = match &sticker {
        Some(_) => false,
        None => {
            message.get("sticker").is_some_and(|raw| !raw.is_null())
                || (text.is_empty() && file.is_none())
        }
    };
    let thread_id = message
        .get("message_thread_id")
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
        .map(|id| id.to_string());
    let sender = message.get("from").and_then(Value::as_object);
    let user_id = sender
        .and_then(|sender| identifier(sender.get("id")))
        .unwrap_or_default();
    let username = sender.and_then(|sender| sender.get("username"));
    let external_username = username
        .filter(|name| truthy(name))
        .cloned()
        .unwrap_or_else(|| json!(user_id));
    let mut content = if text.is_empty() { caption } else { text };

    let mut metadata = chat_metadata(payload, &chat_id, conversation_type);
    let mut set = |key: &str, value: Value| {
        metadata.insert(key.to_owned(), value);
    };
    set("platform_destination", json!(chat_id));
    set("mentioned", json!(mentions_bot(&content, update, bot)));
    set("user_id", json!(user_id));
    set("username", json!(username));
    set("external_username", external_username.clone());
    if let Some(reply_id @ (Value::String(_) | Value::Bool(_) | Value::Number(_))) =
        update.pointer("/reply_to_message/message_id")
        && !reply_id.is_f64()
    {
        set("reply_to_message_id", json!(identifier(Some(reply_id))));
    }
    if let Some(thread_id) = &thread_id {
        set("message_thread_id", json!(thread_id));
        set("is_topic_message", json!(true));
    }
    let mut files = Vec::new();
    if let Some(file) = file {
        set("voice_note", json!(file["media_type"] == "voice"));
        set("telegram_attachment", file.clone());
        files.push(file);
    } else if let Some(sticker) = sticker {
        set("telegram_attachments", json!(sticker.attachments));
        set("telegram_sticker", sticker.metadata);
        set("voice_note", json!(false));
        files = sticker.attachments;
        content = match py_strip(&content) {
            "" => sticker.text,
            written => format!("{written}\n\n{}", sticker.text),
        };
    }
    let mut content_type = if files.is_empty() {
        "text"
    } else {
        "attachment"
    };
    if unsupported {
        // Recorded rather than dropped: the row goes through admission like any inbound message.
        let mut kinds: Vec<&str> = CONTENT_KINDS
            .into_iter()
            .filter(|kind| message.contains_key(*kind))
            .collect();
        if kinds.is_empty() {
            kinds.push("message");
        }
        let listed = kinds.join(", ");
        tracing::warn!(
            update_id = payload["update_id"].as_u64(),
            kinds = listed,
            "Telegram update has no supported content; recorded as unsupported"
        );
        set("telegram_unsupported_kinds", json!(kinds));
        content = format!("[Unsupported Telegram message: {listed}]");
        content_type = "unsupported";
    }
    Some(InboundMessage {
        content,
        content_type: content_type.to_owned(),
        platform_message_id: identifier(message.get("message_id")).filter(|id| !id.is_empty()),
        platform_thread_id: thread_id,
        platform_destination: chat_id,
        sender: Some(user_id)
            .filter(|id| !id.is_empty())
            .map(|platform_user_id| PlatformIdentity {
                platform_user_id,
                display_name: external_username.as_str().map(str::to_owned),
            }),
        attachments: files.iter().map(attachment).collect(),
        metadata,
    })
}

/// The message's photo, document, voice note or video as the metadata records it.
fn media_file(message: &Map<String, Value>) -> Option<Value> {
    let (media, media_type, default_content_type, extension) =
        if let Some(photos) = message.get("photo").and_then(Value::as_array) {
            // The largest size, or the last of several that tie.
            let photo = photos
                .iter()
                .filter_map(Value::as_object)
                .filter(|photo| photo.get("file_id").is_some_and(Value::is_string))
                .max_by_key(|photo| file_size(photo))?;
            (photo, "photo", "image/jpeg", "jpg")
        } else {
            [
                ("document", "application/octet-stream", "bin"),
                ("voice", "audio/ogg", "ogg"),
                ("video", "video/mp4", "mp4"),
            ]
            .into_iter()
            .find_map(|(kind, content_type, extension)| {
                let media = message.get(kind)?.as_object()?;
                Some((media, kind, content_type, extension))
            })?
        };
    let file_id = non_empty(media, "file_id")?;
    let filename = non_empty(media, "file_name").map_or_else(
        || format!("{media_type}_{}.{extension}", unique_id(media, file_id)),
        str::to_owned,
    );
    Some(json!({
        "file_id": file_id,
        "filename": filename,
        "content_type": non_empty(media, "mime_type").unwrap_or(default_content_type),
        "size_bytes": file_size(media),
        "media_type": media_type,
    }))
}

fn attachment(file: &Value) -> InboundAttachment {
    let field = |key| file[key].as_str().map(str::to_owned);
    InboundAttachment {
        platform_file_id: field("file_id").unwrap_or_default(),
        filename: field("filename"),
        content_type: field("content_type"),
        media_type: field("media_type"),
    }
}

/// Whether the text names the bot, or the message replies to it.
fn mentions_bot(text: &str, message: &Value, bot: TelegramBot<'_>) -> bool {
    if let Some(username) = bot.username.filter(|name| !name.is_empty())
        && names_account(text, username)
    {
        return true;
    }
    bot.user_id.is_some_and(|user_id| {
        identifier(message.pointer("/reply_to_message/from/id")).as_deref() == Some(user_id)
    })
}

/// `@username` in any case, standing alone, as Python's `re.IGNORECASE` matches
/// `(?<![A-Za-z0-9_])@username(?![A-Za-z0-9_])`.
fn names_account(text: &str, username: &str) -> bool {
    let text: Vec<char> = text.chars().map(fold).collect();
    let username: Vec<char> = username.chars().map(fold).collect();
    let word = |ch: Option<&char>| ch.is_some_and(|ch| ch.is_ascii_alphanumeric() || *ch == '_');
    (0..text.len()).any(|at| {
        text[at] == '@'
            && text[at + 1..].starts_with(&username)
            && !word(at.checked_sub(1).and_then(|before| text.get(before)))
            && !word(text.get(at + 1 + username.len()))
    })
}

/// A character as Python's case-insensitive ASCII matching sees it: four letters outside
/// ASCII also match `i`, `s` and `k`.
fn fold(ch: char) -> char {
    match ch {
        '\u{130}' | '\u{131}' => 'i',
        '\u{17f}' => 's',
        '\u{212a}' => 'k',
        _ => ch.to_ascii_lowercase(),
    }
}

fn reaction_message(payload: &Value) -> Option<InboundMessage> {
    let update = payload.get("message_reaction")?;
    let chat = update.get("chat")?;
    let chat_id = identifier(chat.get("id"))?;
    let target_id = identifier(update.get("message_id"))?;
    let actor = ["user", "actor_chat"]
        .into_iter()
        .find_map(|key| update.get(key)?.as_object())?;
    let user_id = identifier(actor.get("id"))?;

    let current = reactions(update.get("new_reaction"));
    let previous = reactions(update.get("old_reaction"));
    let without = |items: &[Value], others: &[Value]| -> Vec<Value> {
        items
            .iter()
            .filter(|item| !others.contains(item))
            .cloned()
            .collect()
    };
    let added = without(&current, &previous);
    let removed = without(&previous, &current);
    let (action, content) = match (added.first(), removed.first()) {
        (Some(item), _) => ("added", item["value"].as_str()?.to_owned()),
        (None, Some(item)) => ("removed", format!("-{}", item["value"].as_str()?)),
        (None, None) => return None,
    };
    let external_username = ["username", "title"]
        .into_iter()
        .find_map(|key| actor.get(key).filter(|name| truthy(name)))
        .cloned()
        .unwrap_or_else(|| json!(user_id));

    let mut metadata = chat_metadata(payload, &chat_id, conversation_type(Some(chat)));
    metadata.insert("reaction_target_message_id".to_owned(), json!(target_id));
    metadata.insert("reaction_action".to_owned(), json!(action));
    metadata.insert("reactions_added".to_owned(), json!(added));
    metadata.insert("reactions_removed".to_owned(), json!(removed));
    metadata.insert("external_username".to_owned(), external_username.clone());
    Some(InboundMessage {
        content,
        content_type: "reaction".to_owned(),
        platform_message_id: Some(format!("reaction:{}:{target_id}", event_id(payload))),
        platform_thread_id: None,
        platform_destination: chat_id,
        sender: Some(PlatformIdentity {
            platform_user_id: user_id,
            display_name: external_username.as_str().map(str::to_owned),
        }),
        attachments: Vec::new(),
        metadata,
    })
}

fn reaction_count_message(payload: &Value) -> Option<InboundMessage> {
    let update = payload.get("message_reaction_count")?;
    let chat = update.get("chat")?;
    let chat_id = identifier(chat.get("id"))?;
    let target_id = identifier(update.get("message_id"))?;
    let counts: Vec<Value> = update
        .get("reactions")?
        .as_array()?
        .iter()
        .filter_map(|item| {
            let mut count = reaction(item.get("type")?)?;
            count["total_count"] = item
                .get("total_count")
                .filter(|total| total.is_i64() || total.is_u64())?
                .clone();
            Some(count)
        })
        .collect();
    let content = counts.first()?["value"].as_str()?.to_owned();

    let mut metadata = chat_metadata(payload, &chat_id, conversation_type(Some(chat)));
    metadata.insert("reaction_target_message_id".to_owned(), json!(target_id));
    metadata.insert("reaction_action".to_owned(), json!("count"));
    metadata.insert("reaction_counts".to_owned(), json!(counts));
    Some(InboundMessage {
        content,
        content_type: "reaction".to_owned(),
        platform_message_id: Some(format!("reaction-count:{}:{target_id}", event_id(payload))),
        platform_thread_id: None,
        platform_destination: chat_id,
        sender: None,
        attachments: Vec::new(),
        metadata,
    })
}

fn reactions(value: Option<&Value>) -> Vec<Value> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(reaction)
        .collect()
}

fn reaction(raw: &Value) -> Option<Value> {
    let raw = raw.as_object()?;
    let kind = non_empty(raw, "type")?;
    let value = match kind {
        "emoji" => non_empty(raw, "emoji")?,
        "custom_emoji" => non_empty(raw, "custom_emoji_id")?,
        "paid" => "paid",
        _ => return None,
    };
    Some(json!({"type": kind, "value": value}))
}

/// The update's ID, or a random one so that reactions without it stay distinct.
fn event_id(payload: &Value) -> String {
    payload
        .get("update_id")
        .filter(|id| !id.is_f64() && !id.is_string())
        .and_then(|id| identifier(Some(id)))
        .unwrap_or_else(|| Uuid::new_v4().to_string())
}

fn conversation_type(chat: Option<&Value>) -> &str {
    chat.and_then(|chat| chat.get("type")?.as_str())
        .unwrap_or("unknown")
}

/// The metadata every kind of message starts with.
fn chat_metadata(payload: &Value, chat_id: &str, conversation_type: &str) -> Map<String, Value> {
    [
        ("chat_id", json!(chat_id)),
        ("platform_channel_id", json!(chat_id)),
        ("conversation_type", json!(conversation_type)),
        (
            "conversation_reference",
            json!({"conversation_id": chat_id}),
        ),
        ("telegram_update_id", payload["update_id"].clone()),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect()
}

/// Whether a number lies outside the 64-bit integers. JSON integers that large arrive
/// rounded, so two different IDs could read as one.
fn inexact(value: Option<&Value>) -> bool {
    value
        .filter(|value| value.is_f64())
        .and_then(Value::as_f64)
        .is_some_and(|number| number >= u64::MAX as f64 || number <= i64::MIN as f64)
}

/// A platform ID as Python's `str` writes it. Null, lists, objects and inexact numbers
/// count as missing.
fn identifier(value: Option<&Value>) -> Option<String> {
    match value? {
        number if inexact(Some(number)) => None,
        Value::String(text) => Some(text.clone()),
        Value::Bool(true) => Some("True".to_owned()),
        Value::Bool(false) => Some("False".to_owned()),
        Value::Number(number) if number.is_f64() => number.as_f64().map(python_float_repr),
        Value::Number(number) => Some(number.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// Whether Python counts the value as true.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}
