//! The confinement checks Python's `AuthMiddleware` applies to an admitted class B
//! session: the session headers, then the body, then the project selectors. Each refusal
//! is a 403 whose body carries no `code`, as Python renders it.

use std::borrow::Cow;

use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use gobby_core::admission::{
    BROWSER_PROJECT_MISMATCH, Refusal, json_media_type, json_text, query_pairs, selectors_match,
};
use serde_json::Value;

use super::browser::BrowserSession;
use super::cookie::latin1;

const SESSION_MISMATCH: &str = "Browser session mismatch";
const BODY_REFUSED: &str = "Browser body refused";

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
        return Err(refused(BROWSER_PROJECT_MISMATCH));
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
/// `application/*+json`, it parses as a JSON object, and every selector in it matches. The
/// parse is `json.loads`'s, where a repeated member keeps its last value.
fn body_admitted(headers: &HeaderMap, body: &[u8], project_id: &str, session_id: &str) -> bool {
    let content_type = headers
        .get(CONTENT_TYPE)
        .map(|value| value.as_bytes())
        .unwrap_or_default();
    if !json_media_type(content_type) {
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
