//! Validation and precedence for Telegram Bot API link preview options
//! (`src/gobby/communications/telegram_link_previews.py`).

use serde_json::{Map, Value};

const BOOLEAN_FIELDS: [&str; 4] = [
    "is_disabled",
    "prefer_small_media",
    "prefer_large_media",
    "show_above_text",
];

/// How many unsupported field names an error lists before counting the rest.
const SHOWN_FIELDS: usize = 8;

/// The longest field name an error repeats as it was given.
const SHOWN_KEY_LENGTH: usize = 64;

/// `key` when it is a plain identifier of bounded length, otherwise a placeholder, so an
/// error never repeats arbitrary configuration or message text.
fn shown_key(key: &str) -> &str {
    let plain = !key.is_empty()
        && key.len() <= SHOWN_KEY_LENGTH
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    if plain { key } else { "<unprintable field>" }
}

/// Why a link preview setting was refused; the text is Python's `ValueError` message,
/// except that unsupported field names are bounded and shown only when plain.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LinkPreviewError(pub String);

/// A `LinkPreviewOptions` value checked field by field; `null` is no options.
pub fn normalize_link_preview_options(
    value: &Value,
    field_name: &str,
) -> Result<Option<Map<String, Value>>, LinkPreviewError> {
    let options = match value {
        Value::Null => return Ok(None),
        Value::Object(options) => options,
        _ => {
            return Err(LinkPreviewError(format!(
                "{field_name} must be an object or null"
            )));
        }
    };
    let mut unknown: Vec<&str> = options
        .keys()
        .map(String::as_str)
        .filter(|key| *key != "url" && !BOOLEAN_FIELDS.contains(key))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        let mut shown: Vec<&str> = unknown
            .iter()
            .take(SHOWN_FIELDS)
            .map(|key| shown_key(key))
            .collect();
        let hidden = unknown.len().saturating_sub(SHOWN_FIELDS);
        let more = format!("and {hidden} more");
        if hidden > 0 {
            shown.push(&more);
        }
        return Err(LinkPreviewError(format!(
            "{field_name} contains unsupported fields: {}",
            shown.join(", ")
        )));
    }
    for (key, item) in options {
        if key == "url" {
            if !item.is_string() {
                return Err(LinkPreviewError(format!(
                    "{field_name}.url must be a string"
                )));
            }
        } else if !item.is_boolean() {
            return Err(LinkPreviewError(format!(
                "{field_name}.{key} must be a boolean"
            )));
        }
    }
    Ok(Some(options.clone()))
}

/// A message's `link_preview_options` merged over the channel default; `null` clears it.
pub fn resolve_link_preview_options(
    default: Option<&Map<String, Value>>,
    metadata: &Map<String, Value>,
) -> Result<Option<Map<String, Value>>, LinkPreviewError> {
    let Some(value) = metadata.get("link_preview_options") else {
        return Ok(default.cloned());
    };
    let Some(override_options) =
        normalize_link_preview_options(value, "message link_preview_options")?
    else {
        return Ok(None);
    };
    let mut merged = default.cloned().unwrap_or_default();
    merged.extend(override_options);
    Ok(Some(merged))
}
