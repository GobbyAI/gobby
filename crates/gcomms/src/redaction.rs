//! Redacted, length-bounded text for channel errors and alerts
//! (`src/gobby/communications/redaction.py`).

use std::sync::LazyLock;

use gobby_core::degradation::redact_terminal_output;
use regex::Regex;

/// The marker a cut text ends with.
pub const TRUNCATION_MARKER: &str = "\n…(truncated)";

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
pub fn redact_and_bound(text: &str, max_chars: usize) -> Result<String, BoundTooSmall> {
    let marker = TRUNCATION_MARKER.chars().count();
    if max_chars <= marker {
        return Err(BoundTooSmall);
    }
    let redacted = redact_terminal_output(&BOT_URL_TOKEN.replace_all(text, "${1}<redacted>"));
    if redacted.chars().count() <= max_chars {
        return Ok(redacted);
    }
    let mut bounded: String = redacted.chars().take(max_chars - marker).collect();
    bounded.push_str(TRUNCATION_MARKER);
    Ok(bounded)
}
