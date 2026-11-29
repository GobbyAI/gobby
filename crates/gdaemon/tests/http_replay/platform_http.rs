//! The platform recording form on the Rust side (Python `tests/contracts/platform_http.py`).
//!
//! An http case with `platform_http: true` records the seven [`PLATFORM_RESPONSE_HEADERS`] after
//! the allowlisted (and CORS) headers, the `gobby_session` cookie a response sets as a
//! `session_cookie` object `{name, value, attributes}` after `body`, and a body that is neither
//! JSON nor text as `{"base64": ...}`. The self-replay mirrors that form: the stub re-sends the
//! recorded cookie as a Set-Cookie header and serves a base64 body as its bytes, and the parser
//! keeps the seven headers, derives the cookie object and encodes a binary body. A case without
//! the key replays as before.

use std::net::SocketAddr;

use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use gobby_test_support::corpus_v2::is_json;
use serde_json::{Map, Value, json};

use super::corpus::Case;
use super::differential::{
    DifferentialError, RecordedTarget, answer_parts, exchange, parse_response_for_case,
    recorded_target_task, serve_recorded,
};

/// Base64 as Python's `base64.b64decode(text, validate=True)` reads it: the standard alphabet
/// with its padding required, and the unused bits of a last symbol not checked.
pub const PYTHON_BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
);

/// The media types besides `text/*`, `*+json` and `*+xml` that a platform case records as text
/// (Python `platform_http._TEXT_TYPES`).
const TEXT_TYPES: [&str; 2] = ["application/xml", "application/javascript"];

/// The cookie a platform case records (Python `platform_http.SESSION_COOKIE`).
pub const SESSION_COOKIE: &str = "gobby_session";

/// The response key the cookie object is recorded under (Python `platform_http.COOKIE_KEY`).
pub const COOKIE_KEY: &str = "session_cookie";

/// The response headers a platform case keeps after the allowlisted and CORS headers, in order
/// (Python `platform_http.PLATFORM_RESPONSE_HEADERS`).
pub const PLATFORM_RESPONSE_HEADERS: [&str; 7] = [
    "location",
    "referrer-policy",
    "content-disposition",
    "etag",
    "accept-ranges",
    "content-range",
    "content-length",
];

/// What the stub serves for a platform recording beyond its recorded headers: the Set-Cookie
/// value that carries the recorded `session_cookie`, when there is one, and the body bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StubAnswer {
    pub set_cookie: Option<String>,
    pub body: Vec<u8>,
}

/// The cookie header and body bytes the stub answers the platform recording `recorded` with.
///
/// A recorded `session_cookie` becomes one Set-Cookie value, with an empty value quoted as
/// Starlette clears a cookie. A `{"base64": ...}` body off a JSON content type is served as its
/// bytes. A JSON body is padded with trailing spaces up to the recorded `content-length`, which is
/// the length Python sent before a secret in the body was redacted; the padding leaves the parsed
/// value unchanged.
pub fn stub_answer(recorded: &Value) -> StubAnswer {
    let set_cookie = recorded.get(COOKIE_KEY).map(|cookie| {
        let value = match cookie["value"].as_str().unwrap_or_default() {
            "" => "\"\"",
            value => value,
        };
        let mut parts = vec![format!(
            "{}={value}",
            cookie["name"].as_str().unwrap_or(SESSION_COOKIE)
        )];
        parts.extend(
            cookie["attributes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned),
        );
        parts.join("; ")
    });
    let content_type = recorded["headers"]["content-type"].as_str();
    let body = match &recorded["body"] {
        Value::Null => Vec::new(),
        Value::String(text) if !is_json(content_type) => text.clone().into_bytes(),
        Value::Object(map) if !is_json(content_type) && map.len() == 1 => {
            let encoded = map
                .get("base64")
                .and_then(Value::as_str)
                .expect("a recorded non-JSON object body is {\"base64\": <string>}");
            PYTHON_BASE64
                .decode(encoded)
                .expect("a recorded base64 body decodes")
        }
        body => {
            let mut bytes = serde_json::to_vec(body).expect("serialize recorded body");
            let recorded_length = recorded["headers"]["content-length"]
                .as_str()
                .and_then(|length| length.parse::<usize>().ok());
            if let Some(length) = recorded_length.filter(|length| *length > bytes.len()) {
                bytes.resize(length, b' ');
            }
            bytes
        }
    };
    StubAnswer { set_cookie, body }
}

/// Parse one raw answer in the platform form: `{status, headers, body}`, plus `session_cookie`
/// when the answer sets the `gobby_session` cookie (Python `http_corpus.normalize_response` with
/// `platform_http`). The headers are the allowlisted and CORS headers, then the seven platform
/// headers in order; the body is JSON, text or base64 by its content type alone.
pub fn parse_answer(raw: &[u8], cors_headers: bool) -> Result<Value, DifferentialError> {
    let (status, mut headers, _) = parse_response_for_case(raw, cors_headers)?;
    let (head, body) = answer_parts(raw)?;
    let lines: Vec<(&str, &str)> = head
        .lines()
        .skip(1)
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim(), value.trim()))
        })
        .collect();
    let values = |wanted: &str| -> Vec<&str> {
        lines
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| *value)
            .collect()
    };
    for name in PLATFORM_RESPONSE_HEADERS {
        let found = values(name);
        if !found.is_empty() {
            headers.insert(name.to_owned(), Value::String(found.join(", ")));
        }
    }
    let content_type = values("content-type").join(", ");
    let mut answer = Map::new();
    answer.insert("status".to_owned(), json!(status));
    answer.insert("headers".to_owned(), Value::Object(headers));
    answer.insert("body".to_owned(), response_body(&content_type, &body)?);
    let cookie = values("set-cookie")
        .into_iter()
        .filter_map(session_cookie)
        .next_back();
    if let Some(cookie) = cookie {
        answer.insert(COOKIE_KEY.to_owned(), cookie);
    }
    Ok(Value::Object(answer))
}

/// Python `platform_http.response_body`: no body is null, a JSON content type is JSON, a text
/// type is text, and anything else is `{"base64": ...}`.
fn response_body(content_type: &str, body: &[u8]) -> Result<Value, DifferentialError> {
    if body.is_empty() {
        return Ok(Value::Null);
    }
    if is_json(Some(content_type)) {
        return serde_json::from_slice(body)
            .map_err(|error| DifferentialError::Shape(format!("the body is not JSON: {error}")));
    }
    let media = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let text = media.starts_with("text/")
        || TEXT_TYPES.contains(&media.as_str())
        || media.ends_with("+json")
        || media.ends_with("+xml");
    Ok(if text {
        Value::String(String::from_utf8_lossy(body).into_owned())
    } else {
        json!({"base64": PYTHON_BASE64.encode(body)})
    })
}

/// The `gobby_session` cookie one Set-Cookie value sets, split on `;` only because an `expires`
/// attribute holds a comma, with a quoted value unquoted (Python `platform_http.session_cookie`).
fn session_cookie(header: &str) -> Option<Value> {
    let mut parts = header.split(';').map(str::trim);
    let (name, value) = parts.next()?.split_once('=')?;
    if name.trim() != SESSION_COOKIE {
        return None;
    }
    let value = value.trim();
    let value = if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        &value[1..value.len() - 1]
    } else {
        value
    };
    let attributes: Vec<&str> = parts.filter(|part| !part.is_empty()).collect();
    Some(json!({"name": SESSION_COOKIE, "value": value, "attributes": attributes}))
}

/// The stub target that answers `recorded` for `case`: a platform case's stub also re-sends its
/// session cookie and serves its body by [`stub_answer`]; any other case's stub is
/// [`recorded_target_task`], unchanged.
pub async fn case_target(case: &Case, recorded: &Value) -> RecordedTarget {
    if !case.platform_http {
        return recorded_target_task(recorded).await;
    }
    let answer = stub_answer(recorded);
    let cookie = answer
        .set_cookie
        .map(|value| ("set-cookie".to_owned(), value));
    serve_recorded(recorded, cookie.into_iter().collect(), answer.body).await
}

/// Send the case's request to `addr` and observe the answer as `{status, headers, body}`, in the
/// platform form ([`parse_answer`]) when the case opts in to it.
pub async fn send_case(
    addr: SocketAddr,
    request: &Value,
    case: &Case,
) -> Result<Value, DifferentialError> {
    let raw = exchange(addr, request).await?;
    if case.platform_http {
        return parse_answer(&raw, case.cors_headers);
    }
    let (status, headers, body) = parse_response_for_case(&raw, case.cors_headers)?;
    Ok(json!({"status": status, "headers": headers, "body": body}))
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    use super::super::corpus::{Case, parse_case};
    use super::super::corpus_pilot::V3_KEY_ORDER;
    use super::super::differential::parse_response_for_case;
    use super::super::{Replay, Transports, classify, no_waivers, observe, open_window};
    use super::*;

    const SIGNED_IN: [&str; 4] = ["HttpOnly", "Max-Age=2592000", "Path=/", "SameSite=lax"];

    fn signed_in_cookie(value: &str) -> Value {
        json!({"name": SESSION_COOKIE, "value": value, "attributes": SIGNED_IN})
    }

    /// A schema 3 platform case with its keys in the loader's order.
    fn platform_case(name: &str, request: Value, response: Value, mask: Value) -> Case {
        let ledger_key = format!(
            "HTTP {} {}",
            request["method"].as_str().expect("method"),
            request["path"].as_str().expect("path")
        );
        let given = json!({
            "schema_version": 3,
            "name": name,
            "kind": "http",
            "family": "platform_probe",
            "backend": "up",
            "credential": "none",
            "ledger_key": ledger_key,
            "request": request,
            "response": response,
            "platform_http": true,
            "mask": mask,
        });
        let ordered: Map<String, Value> = V3_KEY_ORDER
            .iter()
            .filter_map(|key| Some(((*key).to_owned(), given.get(*key)?.clone())))
            .collect();
        parse_case(&Value::Object(ordered)).expect("the platform case loads")
    }

    fn request(method: &str, path: &str) -> Value {
        json!({"method": method, "path": path, "query": {}, "headers": {}, "body": null})
    }

    async fn self_replay(case: &Case) -> Replay {
        let home = tempfile::tempdir().expect("home");
        let window = open_window();
        let observed = observe(case, home.path(), &window, &Transports::recorded())
            .await
            .expect("observe");
        classify(case, &no_waivers(), &observed, &window).expect("classify")
    }

    #[test]
    fn the_stub_resends_a_recorded_session_cookie_as_set_cookie() {
        let recorded = json!({
            "status": 200,
            "headers": {"content-type": "application/json"},
            "body": {"ok": true},
            "session_cookie": signed_in_cookie("@redacted:session_cookie@"),
        });
        assert_eq!(
            stub_answer(&recorded).set_cookie.as_deref(),
            Some(
                "gobby_session=@redacted:session_cookie@; HttpOnly; Max-Age=2592000; Path=/; SameSite=lax"
            ),
            "the stub sends the recorded cookie object as one Set-Cookie value"
        );
        let cleared = json!({
            "status": 200,
            "headers": {},
            "body": null,
            "session_cookie": {"name": SESSION_COOKIE, "value": "", "attributes": ["@mask@", "Max-Age=0", "Path=/"]},
        });
        assert_eq!(
            stub_answer(&cleared).set_cookie.as_deref(),
            Some("gobby_session=\"\"; @mask@; Max-Age=0; Path=/"),
            "a cleared cookie is sent with a quoted empty value, as Starlette clears it"
        );
    }

    #[test]
    fn the_stub_serves_a_base64_body_as_its_bytes_and_other_bodies_as_recorded() {
        let binary = json!({
            "status": 200,
            "headers": {"content-type": "application/octet-stream"},
            "body": {"base64": "AAEC/w=="},
        });
        let answer = stub_answer(&binary);
        assert_eq!(answer.body, vec![0, 1, 2, 255], "a base64 body is decoded");
        assert_eq!(answer.set_cookie, None, "no recorded cookie, no Set-Cookie");
        let json_body = json!({
            "status": 200,
            "headers": {"content-type": "application/json"},
            "body": {"base64": "AAEC"},
        });
        assert_eq!(
            stub_answer(&json_body).body,
            br#"{"base64":"AAEC"}"#.to_vec(),
            "a JSON body that holds a base64 key is still JSON"
        );
        let text = json!({
            "status": 200,
            "headers": {"content-type": "text/plain; charset=utf-8"},
            "body": "hello probe",
        });
        assert_eq!(stub_answer(&text).body, b"hello probe".to_vec());
    }

    #[test]
    fn the_parser_keeps_the_seven_platform_headers_only_for_a_platform_case() {
        let raw = b"HTTP/1.1 206 Partial Content\r\ncache-control: no-store\r\ncontent-type: text/plain\r\nlocation: /next\r\nreferrer-policy: no-referrer\r\ncontent-disposition: attachment; filename=\"probe.txt\"\r\netag: \"probe\"\r\naccept-ranges: bytes\r\ncontent-range: bytes 0-4/10\r\ncontent-length: 5\r\ndate: Tue, 01 Mar 2026 12:00:00 GMT\r\n\r\nhello";
        let parsed = parse_answer(raw, false).expect("the answer parses");
        let expected = json!({
            "cache-control": "no-store",
            "content-type": "text/plain",
            "location": "/next",
            "referrer-policy": "no-referrer",
            "content-disposition": "attachment; filename=\"probe.txt\"",
            "etag": "\"probe\"",
            "accept-ranges": "bytes",
            "content-range": "bytes 0-4/10",
            "content-length": "5",
        });
        assert_eq!(parsed["headers"], expected, "the platform headers");
        let keys: Vec<&str> = parsed["headers"]
            .as_object()
            .expect("headers")
            .keys()
            .map(String::as_str)
            .collect();
        let mut order = vec!["cache-control", "content-type"];
        order.extend(PLATFORM_RESPONSE_HEADERS);
        assert_eq!(
            keys, order,
            "the platform headers follow the allowlist, in order"
        );
        assert_eq!(parsed["body"], json!("hello"));
        let (_, default_headers, _) =
            parse_response_for_case(raw, false).expect("the answer parses");
        assert_eq!(
            Value::Object(default_headers),
            json!({"cache-control": "no-store", "content-type": "text/plain"}),
            "a case without platform_http keeps the allowlist alone"
        );
    }

    #[test]
    fn the_parser_derives_the_session_cookie_from_each_set_cookie_line() {
        let raw = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nset-cookie: other=1; Path=/\r\nset-cookie: gobby_session=first; Path=/\r\nset-cookie: gobby_session=second; expires=Tue, 24 Nov 2026 12:00:00 GMT; HttpOnly; Path=/\r\ncontent-length: 2\r\n\r\n{}";
        let parsed = parse_answer(raw, false).expect("the answer parses");
        assert_eq!(
            parsed[COOKIE_KEY],
            json!({
                "name": SESSION_COOKIE,
                "value": "second",
                "attributes": ["expires=Tue, 24 Nov 2026 12:00:00 GMT", "HttpOnly", "Path=/"],
            }),
            "the last gobby_session line wins, split on ';' only"
        );
        let keys: Vec<&str> = parsed
            .as_object()
            .expect("response")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["status", "headers", "body", COOKIE_KEY]);
        assert!(
            parsed["headers"].get("set-cookie").is_none(),
            "Set-Cookie itself is never kept"
        );
        let cleared =
            b"HTTP/1.1 200 OK\r\nset-cookie: gobby_session=\"\"; Max-Age=0; Path=/\r\ncontent-length: 0\r\n\r\n";
        assert_eq!(
            parse_answer(cleared, false).expect("parses")[COOKIE_KEY]["value"],
            json!(""),
            "a quoted empty value is recorded as an empty string"
        );
        let other_only =
            b"HTTP/1.1 200 OK\r\nset-cookie: other=1; Path=/\r\ncontent-length: 0\r\n\r\n";
        assert!(
            parse_answer(other_only, false)
                .expect("parses")
                .get(COOKIE_KEY)
                .is_none(),
            "an answer that sets no gobby_session cookie has no session_cookie key"
        );
    }

    #[test]
    fn the_parser_picks_the_body_form_by_content_type_alone() {
        let answer = |content_type: Option<&str>, body: &[u8]| {
            let mut raw = b"HTTP/1.1 200 OK\r\n".to_vec();
            if let Some(value) = content_type {
                raw.extend_from_slice(format!("content-type: {value}\r\n").as_bytes());
            }
            raw.extend_from_slice(format!("content-length: {}\r\n\r\n", body.len()).as_bytes());
            raw.extend_from_slice(body);
            parse_answer(&raw, false).expect("the answer parses")["body"].clone()
        };
        let png = [0x89, b'P', b'N', b'G'];
        let vectors = [
            (
                Some("application/json"),
                &br#"{"a":1}"#[..],
                json!({"a": 1}),
            ),
            (Some("text/plain"), &b"hi"[..], json!("hi")),
            (Some("image/svg+xml"), &b"<svg/>"[..], json!("<svg/>")),
            (Some("application/xml"), &b"<a/>"[..], json!("<a/>")),
            (Some("application/javascript"), &b"x;"[..], json!("x;")),
            (Some("application/problem+json"), &b"{}"[..], json!("{}")),
            (Some("image/png"), &png[..], json!({"base64": "iVBORw=="})),
            (None, &b"AB"[..], json!({"base64": "QUI="})),
        ];
        for (content_type, body, expected) in vectors {
            assert_eq!(answer(content_type, body), expected, "{content_type:?}");
        }
    }

    #[tokio::test]
    async fn a_platform_answer_with_a_session_cookie_and_a_redacted_body_self_replays() {
        // The recorded content-length is the length Python saw, before the key was redacted.
        let case = platform_case(
            "platform_probe_signed_in",
            request("POST", "/api/auth/keys"),
            json!({
                "status": 200,
                "headers": {
                    "cache-control": "no-store",
                    "content-type": "application/json",
                    "content-length": "96",
                },
                "body": {"id": "key-1", "key": "@redacted:api_key@", "label": "corpus"},
                "session_cookie": signed_in_cookie("@redacted:session_cookie@"),
            }),
            json!([]),
        );
        assert_eq!(self_replay(&case).await, Replay::Match, "{}", case.name);
    }

    #[tokio::test]
    async fn a_platform_answer_with_a_binary_body_self_replays() {
        let case = platform_case(
            "platform_probe_binary",
            request("GET", "/api/files/image"),
            json!({
                "status": 200,
                "headers": {
                    "content-type": "image/png",
                    "content-disposition": "inline; filename=\"probe.png\"",
                    "etag": "\"probe\"",
                    "accept-ranges": "bytes",
                    "content-length": "4",
                },
                "body": {"base64": "iVBORw=="},
            }),
            json!([]),
        );
        assert_eq!(self_replay(&case).await, Replay::Match, "{}", case.name);
    }

    #[tokio::test]
    async fn a_platform_redirect_that_sets_a_cookie_self_replays() {
        let case = platform_case(
            "platform_probe_redirect",
            request("GET", "/api/auth/sign-in"),
            json!({
                "status": 303,
                "headers": {
                    "location": "/",
                    "referrer-policy": "no-referrer",
                    "content-length": "0",
                },
                "body": null,
                "session_cookie": signed_in_cookie("@redacted:session_cookie@"),
            }),
            json!([]),
        );
        assert_eq!(self_replay(&case).await, Replay::Match, "{}", case.name);
    }

    #[tokio::test]
    async fn a_platform_answer_that_clears_the_cookie_self_replays_with_its_mask() {
        let case = platform_case(
            "platform_probe_cleared",
            request("POST", "/api/auth/logout"),
            json!({
                "status": 200,
                "headers": {"content-type": "application/json", "content-length": "23"},
                "body": {"status": "logged_out"},
                "session_cookie": {
                    "name": SESSION_COOKIE,
                    "value": "",
                    "attributes": ["@mask@", "Max-Age=0", "Path=/", "SameSite=lax"],
                },
            }),
            json!(["/response/session_cookie/attributes/0"]),
        );
        assert_eq!(self_replay(&case).await, Replay::Match, "{}", case.name);
    }
}
