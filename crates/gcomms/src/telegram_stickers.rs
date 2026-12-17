//! Telegram sticker normalization, a port of
//! `src/gobby/communications/telegram_stickers.py`.

use serde_json::{Map, Value, json};

use crate::telegram_formatting::py_strip;

/// A supported sticker: its image, and the thumbnail of an animated or video one.
pub(crate) struct Sticker {
    pub(crate) attachments: Vec<Value>,
    pub(crate) metadata: Value,
    /// What the sticker reads as: its emoji when Telegram sent one.
    pub(crate) text: String,
}

/// The message's sticker, or `None` when it has none the daemon can download.
pub(crate) fn telegram_sticker(message: &Value) -> Option<Sticker> {
    let sticker = message.get("sticker")?.as_object()?;
    let file_id = non_empty(sticker, "file_id")?;
    let flag = |key| sticker.get(key).and_then(Value::as_bool) == Some(true);
    let (format, content_type, extension) = match (flag("is_animated"), flag("is_video")) {
        (true, true) => return None,
        (true, false) => ("animated", "application/x-tgsticker", "tgs"),
        (false, true) => ("video", "video/webm", "webm"),
        (false, false) => ("static", "image/webp", "webp"),
    };
    let mut attachments = vec![json!({
        "file_id": file_id,
        "filename": format!("sticker_{}.{extension}", unique_id(sticker, file_id)),
        "content_type": content_type,
        "size_bytes": file_size(sticker),
        "media_type": "sticker",
    })];
    if format != "static"
        && let Some(thumbnail) = sticker.get("thumbnail").and_then(Value::as_object)
        && let Some(thumbnail_id) = non_empty(thumbnail, "file_id")
    {
        attachments.push(json!({
            "file_id": thumbnail_id,
            "filename": format!("sticker_thumbnail_{}.webp", unique_id(thumbnail, thumbnail_id)),
            "content_type": "image/webp",
            "size_bytes": file_size(thumbnail),
            "media_type": "sticker_thumbnail",
        }));
    }
    let emoji = non_empty(sticker, "emoji");
    Some(Sticker {
        attachments,
        metadata: json!({
            "format": format,
            "emoji": emoji,
            "set_name": non_empty(sticker, "set_name"),
            "type": non_empty(sticker, "type"),
        }),
        text: py_strip(&format!("Telegram sticker {}", emoji.unwrap_or_default())).to_owned(),
    })
}

/// A field's text, unless it is empty or not a string.
pub(crate) fn non_empty<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// Telegram's stable ID for a file, or the download ID when it sent none.
pub(crate) fn unique_id<'a>(file: &'a Map<String, Value>, file_id: &'a str) -> &'a str {
    non_empty(file, "file_unique_id").unwrap_or(file_id)
}

/// The size Telegram reported, or 0.
pub(crate) fn file_size(file: &Map<String, Value>) -> u64 {
    file.get("file_size").and_then(Value::as_u64).unwrap_or(0)
}
