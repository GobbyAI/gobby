//! Tool error text: the sanitize, bounded-identity and error-snippet helpers of Python's
//! `gobby.hooks.tool_error_tracker`, byte for byte.
//!
//! Lengths and slices count Unicode scalar values, as Python's `len` and slicing count code
//! points. `sanitize_record_text` collapses control characters and escapes leading Markdown;
//! it redacts nothing. The golden vectors in `tests/fixtures/gw2/error_text.json` pin each
//! function to Python's output.

use std::fmt::Write as _;

use sha2::{Digest, Sha256};

use crate::json::{self, Json};

/// Python `MAX_IDENTITY_COMPONENT_CHARS`.
pub const MAX_IDENTITY_COMPONENT_CHARS: usize = 130;
/// Python `MAX_HASH_NORMALIZATION_DEPTH`.
pub const MAX_HASH_NORMALIZATION_DEPTH: usize = 16;
/// Python `MAX_ERROR_MAPPING_DEPTH`.
pub const MAX_ERROR_MAPPING_DEPTH: usize = 16;

/// Python `_DIGEST_CHARS`.
const DIGEST_CHARS: usize = 8;
/// Python `_IDENTITY_SEPARATOR`.
const IDENTITY_SEPARATOR: &str = "…#";

/// The snippet Python returns when a failure sanitizes to nothing.
const UNKNOWN_FAILURE: &str = r#"{"error":"unknown tool failure"}"#;

/// Python `_digest` (`src/gobby/hooks/tool_error_tracker.py:74-75`): the first eight
/// lowercase hex digits of the SHA-256 of the UTF-8 text.
pub fn digest(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut hex = String::with_capacity(DIGEST_CHARS);
    for byte in &digest[..DIGEST_CHARS / 2] {
        write!(hex, "{byte:02x}").expect("writing to String is infallible");
    }
    hex
}

/// Python `_CONTROL_CHARACTERS`: `[\x00-\x1f\x7f-\x9f]`.
fn is_record_control(character: char) -> bool {
    matches!(character, '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}')
}

/// Python `str.isspace`, which `str.strip()` strips: Unicode `White_Space` plus the
/// separators U+001C to U+001F.
fn is_python_space(character: char) -> bool {
    character.is_whitespace() || matches!(character, '\u{1c}'..='\u{1f}')
}

/// Python `sanitize_record_text` on a string value: each run of control characters becomes
/// one space, the result is stripped, each leading `#` is escaped, and a leading code fence
/// (three backticks or `~~~`) gets one backslash.
pub fn sanitize_record_text(text: &str) -> String {
    let mut collapsed = String::with_capacity(text.len());
    let mut in_control_run = false;
    for character in text.chars() {
        if is_record_control(character) {
            if !in_control_run {
                collapsed.push(' ');
            }
            in_control_run = true;
        } else {
            collapsed.push(character);
            in_control_run = false;
        }
    }
    let stripped = collapsed.trim_matches(is_python_space);
    let without_hashes = stripped.trim_start_matches('#');
    // `#` is one byte, so the byte difference is the count of leading hashes.
    let leading_hashes = stripped.len() - without_hashes.len();
    if leading_hashes > 0 {
        let mut escaped = "\\#".repeat(leading_hashes);
        escaped.push_str(without_hashes);
        return escaped;
    }
    if stripped.starts_with("```") || stripped.starts_with("~~~") {
        return format!("\\{stripped}");
    }
    stripped.to_string()
}

/// Python `render_bounded_identity`: a value of at most 130 characters is returned as is;
/// a longer one keeps its first 120 characters, then `…#` and the value's 8-digit digest.
pub fn render_bounded_identity(value: &str) -> String {
    if value.chars().count() <= MAX_IDENTITY_COMPONENT_CHARS {
        return value.to_string();
    }
    let prefix_chars =
        MAX_IDENTITY_COMPONENT_CHARS - IDENTITY_SEPARATOR.chars().count() - DIGEST_CHARS;
    let prefix: String = value.chars().take(prefix_chars).collect();
    format!("{prefix}{IDENTITY_SEPARATOR}{}", digest(value))
}

/// Python `_bounded_identity`: `render_bounded_identity(sanitize_record_text(value))`.
pub fn bounded_identity(value: &str) -> String {
    render_bounded_identity(&sanitize_record_text(value))
}

/// Python `_stable_type_marker` for the type a JSON value decodes to.
fn stable_type_marker(value: &Json) -> Json {
    let type_name = match value {
        Json::Null => "builtins.NoneType",
        Json::Bool(_) => "builtins.bool",
        Json::Int(_) => "builtins.int",
        Json::Float(_) => "builtins.float",
        Json::Str(_) => "builtins.str",
        Json::Array(_) => "builtins.list",
        Json::Object(_) => "builtins.dict",
    };
    Json::Object(vec![(
        "__type__".to_string(),
        Json::Str(type_name.to_string()),
    )])
}

/// Python `_normalize_hash_value`: a value at depth 16 or deeper becomes its type marker.
/// JSON values hold no cycles, sets or foreign objects, so those branches have no input.
fn normalize_hash_value(value: &Json, depth: usize) -> Json {
    if depth >= MAX_HASH_NORMALIZATION_DEPTH {
        return stable_type_marker(value);
    }
    match value {
        Json::Object(entries) => Json::Object(
            entries
                .iter()
                .map(|(key, item)| (key.clone(), normalize_hash_value(item, depth + 1)))
                .collect(),
        ),
        Json::Array(items) => Json::Array(
            items
                .iter()
                .map(|item| normalize_hash_value(item, depth + 1))
                .collect(),
        ),
        scalar => scalar.clone(),
    }
}

/// Python `_canonical_json`: the normalized value, compact, key-sorted and not ASCII-escaped.
pub fn canonical_json(value: &Json) -> String {
    json::dumps(&normalize_hash_value(value, 0), json::RAW_CANONICAL)
        .expect("RAW_CANONICAL allows non-finite floats, so encoding cannot fail")
}

/// The value under `key`; a parsed object holds each key once.
fn member<'a>(entries: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    entries
        .iter()
        .find_map(|(name, item)| (name == key).then_some(item))
}

/// A nested mapping's error text, when it is non-empty (Python's `if found:`).
fn nested_error_text(entries: &[(String, Json)], depth: usize) -> Option<String> {
    mapping_error_text(entries, depth).filter(|found| !found.is_empty())
}

/// Python `_mapping_error_text`. Like Python, the `isError` branch can return an empty
/// string when every content text is empty.
fn mapping_error_text(entries: &[(String, Json)], depth: usize) -> Option<String> {
    if depth >= MAX_ERROR_MAPPING_DEPTH {
        return None;
    }
    for key in ["error", "errors"] {
        match member(entries, key) {
            Some(Json::Str(text)) if !text.is_empty() => return Some(text.clone()),
            Some(Json::Object(nested)) => {
                if let Some(found) = nested_error_text(nested, depth + 1) {
                    return Some(found);
                }
                if let Some(Json::Str(message)) = member(nested, "message")
                    && !message.is_empty()
                {
                    return Some(message.clone());
                }
            }
            _ => {}
        }
    }

    let flagged = |key: &str| matches!(member(entries, key), Some(Json::Bool(true)));
    if (flagged("isError") || flagged("is_error"))
        && let Some(Json::Array(content)) = member(entries, "content")
    {
        let texts: Vec<&str> = content
            .iter()
            .filter_map(|item| match item {
                Json::Object(fields) => match member(fields, "text") {
                    Some(Json::Str(text)) => Some(text.as_str()),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        if !texts.is_empty() {
            return Some(texts.join("\n"));
        }
    }

    for key in [
        "tool_output",
        "tool_response",
        "tool_result",
        "structuredContent",
    ] {
        match member(entries, key) {
            Some(Json::Object(nested)) => {
                if let Some(found) = nested_error_text(nested, depth + 1) {
                    return Some(found);
                }
            }
            Some(Json::Str(text)) if !text.is_empty() => return Some(text.clone()),
            _ => {}
        }
    }
    None
}

/// Python `extract_error_snippet` on a JSON result: a string is the text itself, an object
/// yields its first error text (or its canonical JSON when it has none), and any other value
/// is its canonical JSON. The text is sanitized, and an empty result becomes
/// `{"error":"unknown tool failure"}`.
pub fn extract_error_snippet(result: &Json) -> String {
    extract_edited_error_snippet(result, |text| text)
}

/// [`extract_error_snippet`] with `edit` applied to the chosen text before it is sanitized, so
/// the edit never changes which text is chosen.
pub fn extract_edited_error_snippet(result: &Json, edit: impl FnOnce(String) -> String) -> String {
    let text = match result {
        Json::Str(text) => text.clone(),
        Json::Object(entries) => mapping_error_text(entries, 0)
            .filter(|found| !found.is_empty())
            .unwrap_or_else(|| canonical_json(result)),
        other => canonical_json(other),
    };
    let sanitized = sanitize_record_text(&edit(text));
    if sanitized.is_empty() {
        return UNKNOWN_FAILURE.to_string();
    }
    sanitized
}
