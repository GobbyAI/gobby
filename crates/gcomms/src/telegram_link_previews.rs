//! Validation and precedence for Telegram Bot API link preview options
//! (`src/gobby/communications/telegram_link_previews.py`).

use serde_json::{Map, Value};

/// Why a link preview setting was refused; the text is Python's `ValueError` message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LinkPreviewError(pub String);

/// A `LinkPreviewOptions` value checked field by field; `null` is no options.
pub fn normalize_link_preview_options(
    value: &Value,
    field_name: &str,
) -> Result<Option<Map<String, Value>>, LinkPreviewError> {
    let _ = (value, field_name);
    Ok(None)
}

/// A message's `link_preview_options` merged over the channel default; `null` clears it.
pub fn resolve_link_preview_options(
    default: Option<&Map<String, Value>>,
    metadata: &Map<String, Value>,
) -> Result<Option<Map<String, Value>>, LinkPreviewError> {
    let _ = (default, metadata);
    Ok(None)
}
