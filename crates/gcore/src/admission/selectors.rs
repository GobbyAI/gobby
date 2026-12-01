//! The selector rules a confined browser caller's request is held to: the selectors a JSON
//! body carries at any depth, and the query-string pairs Starlette parses.
//!
//! The front door's confinement and the node-side checks share these functions, so the
//! rule is written once.

use serde_json::Value;

/// Python's `browser_selectors_match`, with the session keys checked whenever a session
/// is given: every project and session selector at any depth must equal the claim.
pub fn selectors_match(body: &Value, project_id: &str, session_id: Option<&str>) -> bool {
    let mut pending = vec![body];
    while let Some(value) = pending.pop() {
        match value {
            Value::Object(map) => {
                for (key, item) in map {
                    let key = key.as_str();
                    if matches!(key, "project_id" | "projectId")
                        && item.as_str() != Some(project_id)
                    {
                        return false;
                    }
                    if let Some(session) = session_id
                        && matches!(key, "session_id" | "sessionId" | "conversation_id")
                        && item.as_str() != Some(session)
                    {
                        return false;
                    }
                    pending.push(item);
                }
            }
            Value::Array(items) => pending.extend(items),
            _ => {}
        }
    }
    true
}

/// Starlette's `QueryParams`: `parse_qsl(query, keep_blank_values=True)`, which splits on
/// `&`, skips empty pairs, reads `+` as a space and percent-decodes names and values as
/// UTF-8 with replacement.
pub fn query_pairs(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (unquote_plus(name), unquote_plus(value))
        })
        .collect()
}

fn unquote_plus(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%'
            && let Some(&[high, low]) = bytes.get(index + 1..index + 3)
            && let (Some(high), Some(low)) = (hex_value(high), hex_value(low))
        {
            out.push(high * 16 + low);
            index += 3;
            continue;
        }
        out.push(if byte == b'+' { b' ' } else { byte });
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(digit: u8) -> Option<u8> {
    char::from(digit)
        .to_digit(16)
        .and_then(|value| u8::try_from(value).ok())
}
