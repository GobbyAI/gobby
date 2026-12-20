//! The v2 request sender of the full-daemon harness: one corpus
//! case over blocking HTTP, and the response-only classifier. The client never reads proxy
//! settings from the environment, so a local proxy setting cannot reroute a replay.

use std::fmt;
use std::io::Read;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::corpus_v2::{RESPONSE_HEADER_ALLOWLIST, is_json, normalized_response, request_target};

/// Per-request timeout, the same ten seconds the gdaemon replay uses, for every route but the
/// hook POST.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// The hook client's window for an ordinary hook POST: ghook's `POST_TIMEOUT`
/// (crates/ghook/src/transport.rs), mirrored by `HOOK_TRANSPORT_WINDOW_SECONDS` in
/// src/gobby/config/hooks.py. The daemon's own hook deadlines expire inside it.
pub const HOOK_POST_TIMEOUT: Duration = Duration::from_secs(30);

/// The hook client's window for a `permission-request` hook POST: ghook's
/// `PERMISSION_REQUEST_POST_TIMEOUT` (crates/ghook/src/transport.rs).
pub const PERMISSION_REQUEST_POST_TIMEOUT: Duration = Duration::from_secs(115);

const HOOKS_ENDPOINT: &str = "/api/hooks/execute";

/// The read timeout for one replayed request. A POST to the hook endpoint waits as long as the
/// real hook client does; every other route keeps [`SEND_TIMEOUT`]. `path` may carry a query
/// string; `hook_type` is the hook body's `hook_type` field, when there is one.
pub fn request_timeout(method: &str, path: &str, hook_type: Option<&str>) -> Duration {
    let route = path.split_once('?').map_or(path, |(route, _)| route);
    if method != "POST" || route != HOOKS_ENDPOINT {
        return SEND_TIMEOUT;
    }
    match hook_type {
        Some("permission-request") => PERMISSION_REQUEST_POST_TIMEOUT,
        _ => HOOK_POST_TIMEOUT,
    }
}

/// The credentials a case's `credential` names: `none`, `operator` or `grant`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Credentials {
    /// The bootstrap API key, sent as `Authorization: Bearer <key>` for `operator` cases.
    pub operator_key: Option<String>,
    /// The grant presentation headers for `grant` cases, as (name, value) pairs.
    pub grant_headers: Vec<(String, String)>,
}

/// A replay step that could not complete.
#[derive(Debug)]
pub enum SendError {
    /// The case names a credential the caller did not supply.
    MissingCredential(String),
    /// The case file is malformed.
    Case(String),
    /// The request did not complete: connect, timeout or I/O.
    Transport(String),
    /// The response could not be captured as the corpus expects.
    Response(String),
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCredential(detail) => write!(f, "missing credential: {detail}"),
            Self::Case(detail) => write!(f, "malformed case: {detail}"),
            Self::Transport(detail) => write!(f, "transport: {detail}"),
            Self::Response(detail) => write!(f, "response: {detail}"),
        }
    }
}

impl std::error::Error for SendError {}

/// The blocking client for the replay. Proxy settings from the environment are ignored,
/// redirects are not followed, so a 3xx is captured as the daemon sent it.
pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .try_proxy_from_env(false)
        .redirects(0)
        .timeout(SEND_TIMEOUT)
        .build()
}

/// Send one case's request to `front_door` (for example `http://127.0.0.1:8080`) and return the
/// captured document `{"response": {"status", "headers", "body"}}`, before normalization.
pub fn send_case(
    agent: &ureq::Agent,
    front_door: &str,
    case: &Value,
    credentials: &Credentials,
) -> Result<Value, SendError> {
    let name = case_name(case);
    let request = &case["request"];
    let method = request["method"]
        .as_str()
        .ok_or_else(|| SendError::Case(format!("{name}: request method")))?;
    let target = request_target(request);
    let timeout = request_timeout(method, &target, request["body"]["hook_type"].as_str());
    let url = format!("{front_door}{target}");
    let headers_object = request["headers"]
        .as_object()
        .ok_or_else(|| SendError::Case(format!("{name}: request headers")))?;
    let body = match &request["body"] {
        Value::Null => None,
        body => Some(
            serde_json::to_vec(body)
                .map_err(|error| SendError::Case(format!("{name}: body: {error}")))?,
        ),
    };
    // The order of tests/contracts/http_corpus.py:send_case: the credential's headers first, then
    // the case's own headers, which replace a credential header of the same name.
    let mut headers = vec![("host".to_owned(), "localhost".to_owned())];
    if body.is_some() {
        merge_header(&mut headers, "content-type", "application/json");
    }
    let credential = case["credential"].as_str().unwrap_or("none");
    for (header, value) in credential_headers(&name, credential, credentials)? {
        merge_header(&mut headers, &header, &value);
    }
    for (header, value) in headers_object {
        let value = value
            .as_str()
            .ok_or_else(|| SendError::Case(format!("{name}: header {header:?} value")))?;
        merge_header(&mut headers, header, value);
    }
    let mut outgoing = agent.request(method, &url).timeout(timeout);
    for (header, value) in &headers {
        outgoing = outgoing.set(header, value);
    }
    let result = match body {
        None => outgoing.call(),
        Some(bytes) => outgoing.send_bytes(&bytes),
    };
    let response = match result {
        Ok(response) => response,
        Err(ureq::Error::Status(_, response)) => response,
        Err(ureq::Error::Transport(error)) => {
            return Err(SendError::Transport(format!(
                "{name}: {error} (timeout {}s)",
                timeout.as_secs()
            )));
        }
    };
    capture(&name, response)
}

/// The response-only comparison: the captured response and the case's recorded response, after
/// the same redaction and masks, must be equal. Database deltas and side effects are compared by
/// the replay driver, not here.
pub fn classify_response(case: &Value, captured: Value) -> Result<(), String> {
    let name = case_name(case);
    let expected = normalized_response(case.clone(), &case["mask"]);
    let actual = normalized_response(captured, &case["mask"]);
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "{name}: response differs\nexpected: {expected}\nactual:   {actual}"
        ))
    }
}

fn case_name(case: &Value) -> String {
    case["name"].as_str().unwrap_or("<unnamed>").to_owned()
}

/// The headers a `credential` recipe names (tests/contracts/http_corpus.py:credential_headers).
fn credential_headers(
    name: &str,
    credential: &str,
    credentials: &Credentials,
) -> Result<Vec<(String, String)>, SendError> {
    match credential {
        "none" => Ok(Vec::new()),
        "operator" => credentials
            .operator_key
            .as_ref()
            .map(|key| vec![("Authorization".to_owned(), format!("Bearer {key}"))])
            .ok_or_else(|| SendError::MissingCredential(format!("{name}: operator key"))),
        "grant" if credentials.grant_headers.is_empty() => Err(SendError::MissingCredential(
            format!("{name}: grant headers"),
        )),
        "grant" => Ok(credentials.grant_headers.clone()),
        other => Err(SendError::Case(format!(
            "{name}: unknown credential {other:?}"
        ))),
    }
}

/// Set `name` to `value`, replacing any header of that name whatever its case. ureq's `set`
/// replaces only an exact-case match for names that do not start with `x-`, and appends for those
/// that do, so the list keeps one entry per name before anything reaches ureq.
fn merge_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
    headers.push((name.to_owned(), value.to_owned()));
}

/// Capture a response the way the replay does: allowlisted headers, then the body as JSON when
/// the content type says so, as text otherwise, and null when empty.
fn capture(name: &str, response: ureq::Response) -> Result<Value, SendError> {
    let status = response.status();
    let content_type = response.header("content-type").map(str::to_owned);
    let headers: Map<String, Value> = RESPONSE_HEADER_ALLOWLIST
        .iter()
        .filter_map(|header| {
            response
                .header(header)
                .map(|value| ((*header).to_owned(), Value::String(value.to_owned())))
        })
        .collect();
    let mut raw = Vec::new();
    response
        .into_reader()
        .read_to_end(&mut raw)
        .map_err(|error| SendError::Transport(format!("{name}: reading the body: {error}")))?;
    let body = if raw.is_empty() {
        Value::Null
    } else if is_json(content_type.as_deref()) {
        serde_json::from_slice(&raw)
            .map_err(|error| SendError::Response(format!("{name}: json body: {error}")))?
    } else {
        Value::String(
            String::from_utf8(raw)
                .map_err(|error| SendError::Response(format!("{name}: utf-8 body: {error}")))?,
        )
    };
    Ok(json!({"response": {"status": status, "headers": headers, "body": body}}))
}

/// The status of a `GET` to `url`, with no credential. A non-2xx status is returned, not an error.
pub fn get_status(url: &str) -> Result<u16, SendError> {
    match agent().get(url).call() {
        Ok(response) => Ok(response.status()),
        Err(ureq::Error::Status(status, _)) => Ok(status),
        Err(ureq::Error::Transport(error)) => Err(SendError::Transport(format!("{url}: {error}"))),
    }
}

/// A JSON `POST` to `url`, with an optional operator bearer. Returns the status and the parsed
/// body, whatever the status is.
pub fn post_json(url: &str, bearer: Option<&str>, body: &Value) -> Result<(u16, Value), SendError> {
    let mut outgoing = agent().post(url).set("content-type", "application/json");
    if let Some(key) = bearer {
        outgoing = outgoing.set("Authorization", &format!("Bearer {key}"));
    }
    let result = outgoing.send_bytes(
        &serde_json::to_vec(body)
            .map_err(|error| SendError::Case(format!("{url}: body: {error}")))?,
    );
    let response = match result {
        Ok(response) => response,
        Err(ureq::Error::Status(_, response)) => response,
        Err(ureq::Error::Transport(error)) => {
            return Err(SendError::Transport(format!("{url}: {error}")));
        }
    };
    let status = response.status();
    let captured = capture(url, response)?;
    Ok((status, captured["response"]["body"].clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ordinary_hook_post_gets_the_hook_client_window() {
        assert_eq!(
            request_timeout("POST", "/api/hooks/execute", Some("session-start")),
            Duration::from_secs(30)
        );
        assert_eq!(
            request_timeout("POST", "/api/hooks/execute", None),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn a_hook_post_with_a_query_string_gets_the_hook_client_window() {
        assert_eq!(
            request_timeout(
                "POST",
                "/api/hooks/execute?source=claude",
                Some("pre-tool-use")
            ),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn a_permission_request_hook_gets_the_long_window() {
        assert_eq!(
            request_timeout("POST", "/api/hooks/execute", Some("permission-request")),
            Duration::from_secs(115)
        );
    }

    #[test]
    fn every_other_route_keeps_the_send_timeout() {
        assert_eq!(
            request_timeout("GET", "/api/hooks/execute", None),
            SEND_TIMEOUT
        );
        assert_eq!(request_timeout("POST", "/api/tasks", None), SEND_TIMEOUT);
        assert_eq!(
            request_timeout(
                "POST",
                "/api/hooks/execute/extra",
                Some("permission-request")
            ),
            SEND_TIMEOUT
        );
        assert_eq!(
            request_timeout("POST", "/api/tasks?x=1", Some("permission-request")),
            SEND_TIMEOUT
        );
    }
}
