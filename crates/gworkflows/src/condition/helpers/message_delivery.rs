//! Message delivery classification and pending-message reads
//! (`enforcement/blocking.py:106-110,203-215`; `engine/templating.py:322-343`).

use gobby_core::admission::py_strip;

use crate::condition::HelperError;
use crate::condition::rule_queries::SessionQueries;

/// MCP tools that deliver inter-session mail.
pub const MESSAGE_DELIVERY_TOOLS: [&str; 3] = [
    "get_inter_session_message",
    "get_inter_session_messages",
    "get_attachment",
];

/// Whether the tool delivers mail; pure, with no read.
pub fn is_message_delivery_tool(tool_name: Option<&str>) -> bool {
    tool_name.is_some_and(|name| MESSAGE_DELIVERY_TOOLS.contains(&name))
}

/// Whether an undelivered message waits. A session id Python's `uuid.UUID` refuses is false
/// without a read; for a valid id only the bound reader answers.
pub async fn has_pending_messages(
    sessions: &mut (impl SessionQueries + ?Sized),
    session_id: &str,
) -> Result<bool, HelperError> {
    if !is_session_uuid(session_id) {
        return Ok(false);
    }
    sessions.has_pending_messages(session_id).await
}

/// How many undelivered messages wait; zero without a read for an id that is not a UUID.
pub async fn pending_message_count(
    sessions: &mut (impl SessionQueries + ?Sized),
    session_id: &str,
) -> Result<u64, HelperError> {
    if !is_session_uuid(session_id) {
        return Ok(0);
    }
    sessions.pending_message_count(session_id).await
}

/// `uuid.UUID(str(value))` succeeds (`utils/uuid_validation.py:8-15`): `urn:` and `uuid:`
/// removed, braces stripped, hyphens removed, then 32 characters that `int(text, 16)` reads
/// below 2**128.
pub fn is_session_uuid(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let hex = value.replace("urn:", "").replace("uuid:", "");
    let hex = hex.trim_matches(['{', '}']).replace('-', "");
    hex.chars().count() == 32 && python_int_base16(&hex)
}

/// Whether `int(text, 16)` accepts `text` with a value in `0..2**128`; a 32-character text
/// cannot exceed it.
fn python_int_base16(text: &str) -> bool {
    let text = py_strip(text);
    let rest = text.strip_prefix('+').unwrap_or(text);
    let (prefixed, digits) = match rest.get(..2) {
        Some("0x" | "0X") => (true, &rest[2..]),
        _ => (false, rest),
    };
    let digits = match digits.strip_prefix('_') {
        Some(after) if prefixed => after,
        _ => digits,
    };
    let mut previous_digit = false;
    for c in digits.chars() {
        if c == '_' {
            if !previous_digit {
                return false;
            }
            previous_digit = false;
        } else if c.is_ascii_hexdigit() {
            previous_digit = true;
        } else {
            return false;
        }
    }
    previous_digit
}
