//! Redacted text for channel messages, alerts and log attachments
//! (`src/gobby/communications/redaction.py`).

use std::sync::LazyLock;

use regex::Regex;

use crate::degradation::redact_terminal_output;

/// The marker a cut text ends with.
pub const TRUNCATION_MARKER: &str = "\n…(truncated)";

/// The most UTF-8 bytes a redacted log attachment may hold.
pub const MAX_LOG_ATTACHMENT_BYTES: usize = 64 * 1024;

/// A Telegram Bot API URL's token segment, file downloads included.
static BOT_URL_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(https?://api\.telegram\.org/(?:file/)?bot)[^/\s?#"'<>\\]+"#)
        .unwrap_or_else(|error| panic!("bot URL token pattern: {error}"))
});

/// `max_chars` leaves no room for any text beside the marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("max_chars must exceed {}", TRUNCATION_MARKER.chars().count())]
pub struct BoundTooSmall;

/// Scrub secrets from `text`, then cut it to at most `max_chars` characters (Python's
/// `redact_and_bound`). Redaction runs first, so a cut never leaves a secret fragment too
/// short for the patterns to recognize. Lengths count characters, as Python's `len` does.
///
/// # Errors
///
/// [`BoundTooSmall`] when `max_chars` does not exceed the marker's length.
pub fn redact_and_bound(text: &str, max_chars: usize) -> Result<String, BoundTooSmall> {
    let marker = TRUNCATION_MARKER.chars().count();
    if max_chars <= marker {
        return Err(BoundTooSmall);
    }
    let redacted = redact(text);
    if redacted.chars().count() <= max_chars {
        return Ok(redacted);
    }
    let mut bounded: String = redacted.chars().take(max_chars - marker).collect();
    bounded.push_str(TRUNCATION_MARKER);
    Ok(bounded)
}

/// Scrub secrets from `text` for a document attachment (Python's `redact_for_attachment`).
/// `None` when the redacted text is over [`MAX_LOG_ATTACHMENT_BYTES`] in UTF-8: the caller
/// omits the attachment instead of sending a cut log.
#[must_use]
pub fn redact_for_attachment(text: &str) -> Option<String> {
    Some(redact(text)).filter(|redacted| redacted.len() <= MAX_LOG_ATTACHMENT_BYTES)
}

fn redact(text: &str) -> String {
    redact_terminal_output(&BOT_URL_TOKEN.replace_all(text, "${1}<redacted>"))
}
