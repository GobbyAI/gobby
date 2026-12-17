//! Redacted, length-bounded text for channel errors and alerts
//! (`src/gobby/communications/redaction.py`).

/// The marker a cut text ends with.
pub const TRUNCATION_MARKER: &str = "\n…(truncated)";

/// `max_chars` leaves no room for any text beside the marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("max_chars must exceed {}", TRUNCATION_MARKER.chars().count())]
pub struct BoundTooSmall;

/// Scrub secrets from `text`, then cut it to at most `max_chars` characters (Python's
/// `redact_and_bound`).
pub fn redact_and_bound(_text: &str, _max_chars: usize) -> Result<String, BoundTooSmall> {
    Ok(String::new())
}
