//! The confinement checks Python's `AuthMiddleware` applies to an admitted class B
//! session: the session headers, then the body, then the project selectors. Each refusal
//! is a 403 whose body carries no `code`, as Python renders it.

use std::borrow::Cow;

use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use gobby_core::admission::Refusal;
use serde_json::Value;

use super::browser::{BrowserSession, selectors_match};
use super::cookie::{latin1, py_strip};

const SESSION_MISMATCH: &str = "Browser session mismatch";
const BODY_REFUSED: &str = "Browser body refused";
const PROJECT_MISMATCH: &str = "Browser project mismatch";

/// The confinement checks for an admitted session, in Python's order: session headers,
/// then the body, then the project selectors.
///
/// `path` is the request path and `query` its raw query string. The body's project and
/// session selectors are both checked, where Python's middleware checks only the project.
pub fn confine(
    session: &BrowserSession,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(), Refusal> {
    let claims = &session.claims;
    if headers
        .get_all("x-gobby-session-id")
        .iter()
        .any(|value| latin1(value) != claims.session_id)
    {
        return Err(refused(SESSION_MISMATCH));
    }
    if !body.is_empty() && !body_admitted(headers, body, &claims.project_id, &claims.session_id) {
        return Err(refused(BODY_REFUSED));
    }
    let mut selectors: Vec<Cow<'_, str>> = query
        .map(query_pairs)
        .unwrap_or_default()
        .into_iter()
        .filter(|(key, _)| key == "project_id" || key == "projectId")
        .map(|(_, value)| Cow::Owned(value))
        .collect();
    for name in ["x-gobby-project-id", "x-gobby-caller-project-id"] {
        selectors.extend(
            headers
                .get_all(name)
                .iter()
                .map(|value| Cow::Owned(latin1(value))),
        );
    }
    if let Some(rest) = path.strip_prefix("/api/projects/") {
        let segment = rest.split_once('/').map_or(rest, |(segment, _)| segment);
        if segment != "init" && segment != "register" {
            selectors.push(Cow::Borrowed(segment));
        }
    }
    if selectors.iter().any(|value| value != &claims.project_id) {
        return Err(refused(PROJECT_MISMATCH));
    }
    Ok(())
}

fn refused(message: &'static str) -> Refusal {
    Refusal {
        status: StatusCode::FORBIDDEN,
        code: None,
        message: Cow::Borrowed(message),
    }
}

/// A non-empty body is admitted when its media type is `application/json` or
/// `application/*+json`, it parses as a JSON object, and every selector in it matches.
fn body_admitted(headers: &HeaderMap, body: &[u8], project_id: &str, session_id: &str) -> bool {
    let content_type = headers.get(CONTENT_TYPE).map(latin1).unwrap_or_default();
    let (maintype, subtype) = media_type(&content_type);
    if maintype != "application" || !(subtype == "json" || subtype.ends_with("+json")) {
        return false;
    }
    let Some(text) = json_text(body) else {
        return false;
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value @ Value::Object(_)) => selectors_match(&value, project_id, Some(session_id)),
        _ => false,
    }
}

/// `email.message.Message`'s content type: the part before the first `;`, stripped and
/// lowercased, read as `text/plain` unless it holds exactly one `/`.
fn media_type(value: &str) -> (String, String) {
    let ctype = py_strip(value.split(';').next().unwrap_or_default()).to_lowercase();
    match ctype.split_once('/') {
        Some((main, sub)) if !sub.contains('/') => (main.to_owned(), sub.to_owned()),
        _ => ("text".to_owned(), "plain".to_owned()),
    }
}

/// The body decoded as `json.loads` decodes bytes: the encoding is detected from a byte
/// order mark or the pattern of zero bytes, as `json.detect_encoding` does. A decoded text
/// that still starts with a byte order mark is refused by the parser, as `json.loads`
/// refuses it.
fn json_text(body: &[u8]) -> Option<String> {
    const UTF32_BE: &[u8] = &[0, 0, 0xfe, 0xff];
    const UTF32_LE: &[u8] = &[0xff, 0xfe, 0, 0];
    if let Some(rest) = body.strip_prefix(UTF32_BE) {
        return utf32(rest, u32::from_be_bytes);
    }
    if let Some(rest) = body.strip_prefix(UTF32_LE) {
        return utf32(rest, u32::from_le_bytes);
    }
    if let Some(rest) = body.strip_prefix(&[0xfe, 0xff]) {
        return utf16(rest, u16::from_be_bytes);
    }
    if let Some(rest) = body.strip_prefix(&[0xff, 0xfe]) {
        return utf16(rest, u16::from_le_bytes);
    }
    if let Some(rest) = body.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        return String::from_utf8(rest.to_vec()).ok();
    }
    match body {
        [0, second, ..] if body.len() >= 4 && *second != 0 => utf16(body, u16::from_be_bytes),
        [0, ..] if body.len() >= 4 => utf32(body, u32::from_be_bytes),
        [_, 0, third, fourth, ..] if *third != 0 || *fourth != 0 => utf16(body, u16::from_le_bytes),
        [_, 0, _, _, ..] => utf32(body, u32::from_le_bytes),
        [0, _] => utf16(body, u16::from_be_bytes),
        [_, 0] => utf16(body, u16::from_le_bytes),
        _ => String::from_utf8(body.to_vec()).ok(),
    }
}

fn utf16(bytes: &[u8], read: fn([u8; 2]) -> u16) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units = bytes.chunks_exact(2).map(|pair| read([pair[0], pair[1]]));
    char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .ok()
}

fn utf32(bytes: &[u8], read: fn([u8; 4]) -> u32) -> Option<String> {
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    bytes
        .chunks_exact(4)
        .map(|quad| char::from_u32(read([quad[0], quad[1], quad[2], quad[3]])))
        .collect()
}

/// Starlette's `QueryParams`: `parse_qsl(query, keep_blank_values=True)`, which splits on
/// `&`, skips empty pairs, reads `+` as a space and percent-decodes names and values as
/// UTF-8 with replacement.
fn query_pairs(query: &str) -> Vec<(String, String)> {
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
