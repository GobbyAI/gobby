//! Tool error text: the sanitize, bounded-identity and error-snippet helpers of Python's
//! `gobby.hooks.tool_error_tracker`, byte for byte.
//!
//! Inert until the port lands: every function returns an empty string. The golden vectors in
//! `tests/fixtures/gw2/error_text.json` pin the behavior these bodies must reach.

use crate::json::Json;

/// Python `sanitize_record_text` on a string value.
pub fn sanitize_record_text(_text: &str) -> String {
    String::new()
}

/// Python `render_bounded_identity`.
pub fn render_bounded_identity(_value: &str) -> String {
    String::new()
}

/// Python `_bounded_identity`: `render_bounded_identity(sanitize_record_text(value))`.
pub fn bounded_identity(_value: &str) -> String {
    String::new()
}

/// Python `_canonical_json`.
pub fn canonical_json(_value: &Json) -> String {
    String::new()
}

/// Python `extract_error_snippet`.
pub fn extract_error_snippet(_result: &Json) -> String {
    String::new()
}
