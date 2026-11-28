//! The native guard functions against the MCP SDK's ordered `/mcp` tables.
//!
//! Every expected verdict is the SDK's answer to the same request, read from
//! `mcp/server/streamable_http.py`, `streamable_http_manager.py` and `transport_security.py`
//! (SDK 2.2.0) and observed by driving the SDK's own app with gobby's loopback settings. The
//! host allowance rows follow Python's app factory (`_mcp_transport_security` and
//! `_admitted_mcp_hosts`) and its tests. Two kinds of row differ from the SDK on purpose: a
//! port wildcard admits only a port of digits, where the SDK admits any `host:` prefix; and
//! a pydantic parse or validation message is pinned by its fixed prefix only.

use std::cell::Cell;

use axum::http::{HeaderMap, HeaderName, HeaderValue, Method};
use gobby_daemon::mcp::guards::{
    AnswerBody, Era, Exposure, ExposureMode, HostPolicy, Message, SdkAnswer, Verdict, accept,
    admitted_hosts, configured_hosts, content_type_prefix, era, host, legacy, listener_hosts,
    media_type, message, origin, session_id,
};
use gobby_daemon::mcp::surface::GatewayMount;
use serde_json::{Map, Value, json};

use crate::mcp_runtime::host_policy_at_start_blocking;

/// Hosts a configuration admits beyond loopback: a bare name, the same name on a listed
/// port, and a port wildcard.
const CONFIGURED: [&str; 3] = [
    "node.example.test",
    "node.example.test:8443",
    "wild.example.test:*",
];

/// The node name a fake Tailscale read answers.
const NODE: &str = "tailnode.example.test";

const ACCEPT_BOTH: &str = "application/json, text/event-stream";
const JSON: &str = "application/json";

const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"guard-test","version":"0"}}}"#;
const PING: &str = r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#;
const BATCH: &str = r#"[{"jsonrpc":"2.0","id":7,"method":"ping"}]"#;
const NOTIFICATION: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const RESPONSE: &str = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;

const PARSE: &str = "Parse error: ";
const VALIDATION: &str = "Validation error: ";
/// Stands for the parser's own detail after a fixed prefix.
const DETAIL: &str = "<detail>";

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    map
}

/// The host policy a native runtime started on `bind` builds with `admitted` configured,
/// and `/mcp` not exposed.
fn policy_at_start(bind: &str, admitted: &[&str]) -> Option<HostPolicy> {
    host_policy_at_start_blocking(bind, json!({ "mcp_allowed_hosts": admitted }), None)
}

fn loopback_policy() -> Option<HostPolicy> {
    policy_at_start("127.0.0.1", &CONFIGURED)
}

/// The SDK's plain-text refusal, sent with no content type.
fn text(status: u16, body: &str) -> Verdict {
    Verdict::Answer(SdkAnswer {
        status,
        content_type: None,
        allow: None,
        body: AnswerBody::Text(body.to_owned()),
    })
}

fn rpc_answer(status: u16, code: i64, message: &str) -> SdkAnswer {
    SdkAnswer {
        status,
        content_type: Some(JSON),
        allow: None,
        body: AnswerBody::Rpc {
            code,
            message: message.to_owned(),
        },
    }
}

/// The SDK's JSON-RPC error answer with a null id.
fn rpc(status: u16, code: i64, message: &str) -> Verdict {
    Verdict::Answer(rpc_answer(status, code, message))
}

fn bad_host() -> Verdict {
    text(421, "Invalid Host header")
}

fn bad_origin() -> Verdict {
    text(403, "Invalid Origin header")
}

fn bad_content_type() -> Verdict {
    text(400, "Invalid Content-Type header")
}

fn not_json() -> Verdict {
    rpc(
        415,
        -32600,
        "Unsupported Media Type: Content-Type must be application/json",
    )
}

fn not_acceptable_post() -> Verdict {
    rpc(
        406,
        -32600,
        "Not Acceptable: Client must accept both application/json and text/event-stream",
    )
}

fn not_acceptable_get() -> Verdict {
    rpc(
        406,
        -32600,
        "Not Acceptable: Client must accept text/event-stream",
    )
}

fn missing_session() -> Verdict {
    rpc(400, -32600, "Bad Request: Missing session ID")
}

fn parse_error() -> SdkAnswer {
    rpc_answer(400, -32700, &format!("{PARSE}{DETAIL}"))
}

fn validation_error() -> SdkAnswer {
    rpc_answer(400, -32602, &format!("{VALIDATION}{DETAIL}"))
}

fn accepted() -> Verdict {
    Verdict::Answer(SdkAnswer {
        status: 202,
        content_type: Some(JSON),
        allow: None,
        body: AnswerBody::Empty,
    })
}

fn method_not_allowed() -> Verdict {
    Verdict::Answer(SdkAnswer {
        status: 405,
        content_type: Some(JSON),
        allow: Some("GET, POST, DELETE"),
        body: AnswerBody::Rpc {
            code: -32600,
            message: "Method Not Allowed".to_owned(),
        },
    })
}

/// `answer` with a parser's own detail after a fixed prefix replaced by [`DETAIL`], so a
/// row pins the status, the code and the prefix but not the parser's wording.
fn fixed(mut answer: SdkAnswer) -> SdkAnswer {
    if let AnswerBody::Rpc { message, .. } = &mut answer.body {
        for prefix in [PARSE, VALIDATION] {
            if message.len() > prefix.len() && message.starts_with(prefix) {
                *message = format!("{prefix}{DETAIL}");
            }
        }
    }
    answer
}

fn fixed_verdict(verdict: Verdict) -> Verdict {
    match verdict {
        Verdict::Pass => Verdict::Pass,
        Verdict::Answer(answer) => Verdict::Answer(fixed(answer)),
    }
}

/// Labels the observed value of each row beside its expected value.
type Labelled<T> = Vec<(&'static str, T)>;

/// One table row: its label, its input and its expected value.
type Row<I, T> = (&'static str, I, T);

/// A bind host and the hosts it admits.
type Bind = (&'static str, Vec<&'static str>);

/// The allowed hosts and origins of a loopback bind, or none off loopback.
type Allowance = Option<(Vec<String>, Vec<String>)>;

/// An exposure and the name a fake Tailscale read answers.
type ExposedRead = (Exposure, Option<&'static str>);

/// A mount, the configuration values, and the name a fake Tailscale read answers.
type ListenerStart = (GatewayMount, Value, Option<&'static str>);

/// What a read produced, and how often it asked for the node name.
type Counted<T> = (T, u32);

fn table<I, T>(
    rows: Vec<(&'static str, I, T)>,
    observe: impl Fn(&I) -> T,
) -> (Labelled<T>, Labelled<T>) {
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, input, want) in rows {
        observed.push((label, observe(&input)));
        expected.push((label, want));
    }
    (observed, expected)
}

#[test]
fn era_routes_on_the_first_protocol_version_header_alone() {
    let rows: Vec<(&str, Vec<&str>, Era)> = vec![
        ("absent", vec![], Era::Handshake),
        ("2024-11-05", vec!["2024-11-05"], Era::Handshake),
        ("2025-03-26", vec!["2025-03-26"], Era::Handshake),
        ("2025-06-18", vec!["2025-06-18"], Era::Handshake),
        ("2025-11-25", vec!["2025-11-25"], Era::Handshake),
        ("envelope version", vec!["2026-07-28"], Era::Envelope),
        ("unknown version", vec!["1999-01-01"], Era::Envelope),
        ("empty value", vec![""], Era::Envelope),
        (
            "handshake first",
            vec!["2025-06-18", "2026-07-28"],
            Era::Handshake,
        ),
        (
            "envelope first",
            vec!["2026-07-28", "2025-06-18"],
            Era::Envelope,
        ),
    ];
    let (observed, expected) = table(rows, |values| {
        let pairs: Vec<(&str, &str)> = values
            .iter()
            .map(|value| ("mcp-protocol-version", *value))
            .collect();
        era(&headers(&pairs))
    });
    assert_eq!(observed, expected);
}

#[test]
fn a_loopback_bind_allows_the_sdk_loopback_forms_then_the_admitted_hosts() {
    let loopback_hosts = ["127.0.0.1:*", "localhost:*", "[::1]:*"];
    let loopback_origins = ["http://127.0.0.1:*", "http://localhost:*", "http://[::1]:*"];
    let rows: Vec<Row<Bind, Allowance>> = vec![
        (
            "127.0.0.1, nothing admitted",
            ("127.0.0.1", vec![]),
            Some((strings(&loopback_hosts), strings(&loopback_origins))),
        ),
        (
            "localhost, a name and its listed port",
            (
                "localhost",
                vec!["node.example.test", "node.example.test:8443"],
            ),
            Some((
                strings(&[
                    "127.0.0.1:*",
                    "localhost:*",
                    "[::1]:*",
                    "node.example.test",
                    "node.example.test:8443",
                ]),
                strings(&[
                    "http://127.0.0.1:*",
                    "http://localhost:*",
                    "http://[::1]:*",
                    "https://node.example.test",
                    "https://node.example.test:8443",
                ]),
            )),
        ),
        (
            "::1, a port wildcard",
            ("::1", vec!["wild.example.test:*"]),
            Some((
                strings(&[
                    "127.0.0.1:*",
                    "localhost:*",
                    "[::1]:*",
                    "wild.example.test:*",
                ]),
                strings(&[
                    "http://127.0.0.1:*",
                    "http://localhost:*",
                    "http://[::1]:*",
                    "https://wild.example.test:*",
                ]),
            )),
        ),
        ("0.0.0.0", ("0.0.0.0", vec!["node.example.test"]), None),
        ("::", ("::", vec!["node.example.test"]), None),
        (
            "a tailnet address",
            ("100.100.1.2", vec!["node.example.test"]),
            None,
        ),
        ("another loopback address", ("127.0.0.2", vec![]), None),
        ("upper-case localhost", ("LOCALHOST", vec![]), None),
        ("bracketed ::1", ("[::1]", vec![]), None),
    ];
    let (observed, expected) = table(rows, |(bind, admitted)| {
        policy_at_start(bind, admitted).map(|policy| {
            (
                policy.allowed_hosts().to_vec(),
                policy.allowed_origins().to_vec(),
            )
        })
    });
    assert_eq!(observed, expected);
}

#[test]
fn the_host_check_gives_the_sdk_verdict() {
    let policy = loopback_policy();
    let rows: Vec<(&str, Option<&str>, Verdict)> = vec![
        (
            "127.0.0.1 with a port",
            Some("127.0.0.1:60887"),
            Verdict::Pass,
        ),
        (
            "localhost with a port",
            Some("localhost:60887"),
            Verdict::Pass,
        ),
        ("[::1] with a port", Some("[::1]:60887"), Verdict::Pass),
        ("bare localhost", Some("localhost"), bad_host()),
        ("bare 127.0.0.1", Some("127.0.0.1"), bad_host()),
        ("bare [::1]", Some("[::1]"), bad_host()),
        ("upper-case localhost", Some("LOCALHOST:60887"), bad_host()),
        ("unlisted name", Some("attacker.example.test"), bad_host()),
        ("listed bare name", Some("node.example.test"), Verdict::Pass),
        (
            "listed name with :443",
            Some("node.example.test:443"),
            bad_host(),
        ),
        (
            "listed name and port",
            Some("node.example.test:8443"),
            Verdict::Pass,
        ),
        (
            "listed name, other port",
            Some("node.example.test:9999"),
            bad_host(),
        ),
        (
            "wildcard name with a port",
            Some("wild.example.test:8443"),
            Verdict::Pass,
        ),
        ("wildcard name bare", Some("wild.example.test"), bad_host()),
        ("empty", Some(""), bad_host()),
        ("absent", None, bad_host()),
    ];
    let (observed, expected) = table(rows, |value| {
        let pairs: Vec<(&str, &str)> = value.iter().map(|value| ("host", *value)).collect();
        host(policy.as_ref(), &headers(&pairs))
    });
    assert_eq!(observed, expected);
}

/// Stricter than the SDK, which admits any `host:` prefix of a wildcard entry: the port
/// after a wildcard must be digits.
#[test]
fn a_port_wildcard_admits_only_a_port_of_digits() {
    let policy = loopback_policy();
    let rows: Vec<(&str, (&str, &str), Verdict)> = vec![
        (
            "host, digits",
            ("host", "wild.example.test:8443"),
            Verdict::Pass,
        ),
        (
            "host, empty port",
            ("host", "wild.example.test:"),
            bad_host(),
        ),
        (
            "host, letters",
            ("host", "wild.example.test:abc"),
            bad_host(),
        ),
        (
            "loopback host, digits",
            ("host", "localhost:5173"),
            Verdict::Pass,
        ),
        (
            "loopback host, empty port",
            ("host", "localhost:"),
            bad_host(),
        ),
        (
            "origin, digits",
            ("origin", "http://localhost:5173"),
            Verdict::Pass,
        ),
        (
            "origin, empty port",
            ("origin", "http://localhost:"),
            bad_origin(),
        ),
        (
            "origin, letters",
            ("origin", "https://wild.example.test:abc"),
            bad_origin(),
        ),
    ];
    let (observed, expected) = table(rows, |(name, value)| {
        let map = headers(&[(name, value)]);
        if *name == "host" {
            host(policy.as_ref(), &map)
        } else {
            origin(policy.as_ref(), &map)
        }
    });
    assert_eq!(observed, expected);
}

#[test]
fn the_origin_check_gives_the_sdk_verdict() {
    let policy = loopback_policy();
    let rows: Vec<(&str, Option<&str>, Verdict)> = vec![
        ("absent", None, Verdict::Pass),
        ("empty", Some(""), Verdict::Pass),
        (
            "http localhost",
            Some("http://localhost:5173"),
            Verdict::Pass,
        ),
        (
            "http 127.0.0.1",
            Some("http://127.0.0.1:3000"),
            Verdict::Pass,
        ),
        ("http [::1]", Some("http://[::1]:8080"), Verdict::Pass),
        (
            "https localhost",
            Some("https://localhost:5173"),
            bad_origin(),
        ),
        ("null", Some("null"), bad_origin()),
        (
            "listed name over https",
            Some("https://node.example.test"),
            Verdict::Pass,
        ),
        (
            "listed port over https",
            Some("https://node.example.test:8443"),
            Verdict::Pass,
        ),
        (
            "listed name over http",
            Some("http://node.example.test"),
            bad_origin(),
        ),
        (
            "unlisted name",
            Some("https://attacker.example.test"),
            bad_origin(),
        ),
        (
            "wildcard name with a port",
            Some("https://wild.example.test:9000"),
            Verdict::Pass,
        ),
    ];
    let (observed, expected) = table(rows, |value| {
        let pairs: Vec<(&str, &str)> = value.iter().map(|value| ("origin", *value)).collect();
        origin(policy.as_ref(), &headers(&pairs))
    });
    assert_eq!(observed, expected);
}

#[test]
fn off_loopback_neither_host_nor_origin_is_checked() {
    let open = policy_at_start("0.0.0.0", &CONFIGURED);
    let guarded = loopback_policy();
    let attack = headers(&[("host", "attacker.example.test"), ("origin", "null")]);
    let observed = vec![
        ("host off loopback", host(open.as_ref(), &attack)),
        ("origin off loopback", origin(open.as_ref(), &attack)),
        ("host on loopback", host(guarded.as_ref(), &attack)),
        (
            "origin on loopback",
            origin(guarded.as_ref(), &headers(&[("origin", "null")])),
        ),
    ];
    assert_eq!(
        observed,
        vec![
            ("host off loopback", Verdict::Pass),
            ("origin off loopback", Verdict::Pass),
            ("host on loopback", bad_host()),
            ("origin on loopback", bad_origin()),
        ]
    );
}

#[test]
fn the_content_type_prefix_check_gives_the_sdk_verdict() {
    let rows: Vec<(&str, Option<&str>, Verdict)> = vec![
        ("exact", Some("application/json"), Verdict::Pass),
        (
            "with a charset",
            Some("application/json; charset=utf-8"),
            Verdict::Pass,
        ),
        ("mixed case", Some("Application/JSON"), Verdict::Pass),
        ("upper case", Some("APPLICATION/JSON"), Verdict::Pass),
        ("a longer subtype", Some("application/jsonx"), Verdict::Pass),
        ("a list", Some("application/json,text/plain"), Verdict::Pass),
        ("text", Some("text/plain"), bad_content_type()),
        ("empty", Some(""), bad_content_type()),
        ("absent", None, bad_content_type()),
    ];
    let (observed, expected) = table(rows, |value| {
        let pairs: Vec<(&str, &str)> = value.iter().map(|value| ("content-type", *value)).collect();
        content_type_prefix(&headers(&pairs))
    });
    assert_eq!(observed, expected);
}

#[test]
fn the_media_type_check_gives_the_sdk_verdict() {
    let rows: Vec<(&str, Option<&str>, Verdict)> = vec![
        ("exact", Some("application/json"), Verdict::Pass),
        (
            "with a charset",
            Some("application/json; charset=utf-8"),
            Verdict::Pass,
        ),
        ("a list", Some("application/json,text/plain"), Verdict::Pass),
        (
            "padded list entry",
            Some("text/plain, application/json"),
            Verdict::Pass,
        ),
        ("mixed case", Some("Application/JSON"), not_json()),
        ("upper case", Some("APPLICATION/JSON"), not_json()),
        ("a longer subtype", Some("application/jsonx"), not_json()),
        ("absent", None, not_json()),
    ];
    let (observed, expected) = table(rows, |value| {
        let pairs: Vec<(&str, &str)> = value.iter().map(|value| ("content-type", *value)).collect();
        media_type(&headers(&pairs))
    });
    assert_eq!(observed, expected);
}

#[test]
fn the_accept_check_gives_the_sdk_verdict_per_method() {
    let rows: Vec<Row<(Method, Option<&str>), Verdict>> = vec![
        (
            "POST both",
            (Method::POST, Some(ACCEPT_BOTH)),
            Verdict::Pass,
        ),
        ("POST any", (Method::POST, Some("*/*")), Verdict::Pass),
        (
            "POST subtype wildcards",
            (Method::POST, Some("application/*, text/*")),
            Verdict::Pass,
        ),
        (
            "POST case and parameters",
            (
                Method::POST,
                Some("Application/JSON;q=0.9, TEXT/EVENT-STREAM"),
            ),
            Verdict::Pass,
        ),
        (
            "POST JSON only",
            (Method::POST, Some("application/json")),
            not_acceptable_post(),
        ),
        (
            "POST stream only",
            (Method::POST, Some("text/event-stream")),
            not_acceptable_post(),
        ),
        (
            "POST other",
            (Method::POST, Some("text/html")),
            not_acceptable_post(),
        ),
        (
            "POST empty",
            (Method::POST, Some("")),
            not_acceptable_post(),
        ),
        ("POST absent", (Method::POST, None), not_acceptable_post()),
        (
            "GET stream",
            (Method::GET, Some("text/event-stream")),
            Verdict::Pass,
        ),
        (
            "GET text wildcard",
            (Method::GET, Some("text/*")),
            Verdict::Pass,
        ),
        ("GET any", (Method::GET, Some("*/*")), Verdict::Pass),
        (
            "GET JSON only",
            (Method::GET, Some("application/json")),
            not_acceptable_get(),
        ),
        ("GET absent", (Method::GET, None), not_acceptable_get()),
    ];
    let (observed, expected) = table(rows, |(method, value)| {
        let pairs: Vec<(&str, &str)> = value.iter().map(|value| ("accept", *value)).collect();
        accept(method, &headers(&pairs))
    });
    assert_eq!(observed, expected);
}

#[test]
fn the_body_is_one_json_rpc_message_or_the_sdk_refusal() {
    let rows: Vec<(&str, &str, Result<Message, SdkAnswer>)> = vec![
        ("not JSON", "{not json", Err(parse_error())),
        ("empty", "", Err(parse_error())),
        ("a string", r#""text""#, Err(validation_error())),
        ("a batch of one", BATCH, Err(validation_error())),
        ("an empty batch", "[]", Err(validation_error())),
        (
            "an id without a method",
            r#"{"jsonrpc":"2.0","id":1}"#,
            Err(validation_error()),
        ),
        (
            "no jsonrpc member",
            r#"{"id":1,"method":"ping"}"#,
            Err(validation_error()),
        ),
        (
            "jsonrpc 1.0",
            r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#,
            Err(validation_error()),
        ),
        (
            "a request",
            PING,
            Ok(Message::Request {
                id: json!(7),
                method: "ping".to_owned(),
            }),
        ),
        (
            "a notification",
            NOTIFICATION,
            Ok(Message::Notification {
                method: "notifications/initialized".to_owned(),
            }),
        ),
        ("a response", RESPONSE, Ok(Message::Response)),
        (
            "an error",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"no"}}"#,
            Ok(Message::Response),
        ),
    ];
    let (observed, expected) = table(rows, |body| message(body.as_bytes()).map_err(fixed));
    assert_eq!(observed, expected);
}

/// Bodies that fit more than one JSON-RPC shape, or fit one only loosely, read as the SDK's
/// own message adapter reads them: a valid error member wins over a request, an id that is
/// not an integer or a string leaves a notification, and an error code is a lax integer. A
/// code beyond the signed 64-bit range reads when it is written as an integer and not when it
/// is written as a float, whatever float the parser holds for either.
#[test]
fn a_body_fitting_several_shapes_reads_as_the_sdk_reads_it() {
    let request = |id: Value| {
        Ok(Message::Request {
            id,
            method: "x".to_owned(),
        })
    };
    let notification = || {
        Ok(Message::Notification {
            method: "x".to_owned(),
        })
    };
    let rows: Vec<(&str, &str, Result<Message, SdkAnswer>)> = vec![
        (
            "a request with a result",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","result":{}}"#,
            request(json!(1)),
        ),
        (
            "a request with an error",
            r#"{"jsonrpc":"2.0","id":"1","method":"x","error":{"code":1,"message":"m"}}"#,
            Ok(Message::Response),
        ),
        (
            "a request with params and an error",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","params":{},"error":{"code":1,"message":"m","data":1}}"#,
            Ok(Message::Response),
        ),
        (
            "a request with an error lacking a message",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":1}}"#,
            request(json!(1)),
        ),
        (
            "a result with an error",
            r#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":1,"message":"m"}}"#,
            Ok(Message::Response),
        ),
        (
            "a boolean id",
            r#"{"jsonrpc":"2.0","id":true,"method":"x"}"#,
            notification(),
        ),
        (
            "a null id",
            r#"{"jsonrpc":"2.0","id":null,"method":"x"}"#,
            notification(),
        ),
        (
            "a float id",
            r#"{"jsonrpc":"2.0","id":1.0,"method":"x"}"#,
            notification(),
        ),
        (
            "a null id with an error",
            r#"{"jsonrpc":"2.0","id":null,"method":"x","error":{"code":1,"message":"m"}}"#,
            Ok(Message::Response),
        ),
        (
            "null params",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","params":null}"#,
            request(json!(1)),
        ),
        (
            "list params",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","params":[1]}"#,
            Err(validation_error()),
        ),
        (
            "a numeric method",
            r#"{"jsonrpc":"2.0","method":5}"#,
            Err(validation_error()),
        ),
        (
            "an error without an id",
            r#"{"jsonrpc":"2.0","error":{"code":1,"message":"m"}}"#,
            Err(validation_error()),
        ),
        (
            "a string code",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":"1","message":"m"}}"#,
            Ok(Message::Response),
        ),
        (
            "a padded string code",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":" 7 ","message":"m"}}"#,
            Ok(Message::Response),
        ),
        (
            "a whole float code",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":1.0,"message":"m"}}"#,
            Ok(Message::Response),
        ),
        (
            "a boolean code",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":true,"message":"m"}}"#,
            Ok(Message::Response),
        ),
        (
            "a fractional code",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":1.5,"message":"m"}}"#,
            Err(validation_error()),
        ),
        (
            "a word code",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":"x","message":"m"}}"#,
            Err(validation_error()),
        ),
        (
            "a request with a zero-fraction string code",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":"1.0","message":"m"}}"#,
            Ok(Message::Response),
        ),
        (
            "a request with a two-zero fraction string code",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":"1.00","message":"m"}}"#,
            Ok(Message::Response),
        ),
        (
            "a request with a string code ending in a point",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":"1.","message":"m"}}"#,
            request(json!(1)),
        ),
        (
            "a request with a negative zero-fraction string code",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":"-1.0","message":"m"}}"#,
            Ok(Message::Response),
        ),
        (
            "a request with an exponent string code",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":"1e3","message":"m"}}"#,
            request(json!(1)),
        ),
        (
            "a request with a hexadecimal string code",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":"0x1","message":"m"}}"#,
            request(json!(1)),
        ),
        (
            "a request with an underscored string code",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":"1_0","message":"m"}}"#,
            Ok(Message::Response),
        ),
        (
            "a request with a plus-signed string code",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":"+7","message":"m"}}"#,
            Ok(Message::Response),
        ),
        (
            "a request with an Arabic-Indic digit code",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":"١","message":"m"}}"#,
            request(json!(1)),
        ),
        (
            "a request with a vulgar fraction code",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":"½","message":"m"}}"#,
            request(json!(1)),
        ),
        (
            "a request with a float code of 2^64",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":18446744073709551616.0,"message":"m"}}"#,
            request(json!(1)),
        ),
        (
            "a request with a float code one below -2^63",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":-9223372036854775809.0,"message":"m"}}"#,
            request(json!(1)),
        ),
        (
            "a request with an exponent code of 1e20",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":1e20,"message":"m"}}"#,
            request(json!(1)),
        ),
        (
            "a request with an integer code of 10^20",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":100000000000000000000,"message":"m"}}"#,
            Ok(Message::Response),
        ),
        (
            "a request with an integer code one below -2^63",
            r#"{"jsonrpc":"2.0","id":1,"method":"x","error":{"code":-9223372036854775809,"message":"m"}}"#,
            Ok(Message::Response),
        ),
    ];
    let (observed, expected) = table(rows, |body| message(body.as_bytes()).map_err(fixed));
    assert_eq!(observed, expected);
}

/// The edges of the SDK's lax integer, each probed through the SDK's message adapter: a
/// request carrying an error member reads as a response when its code is a lax integer,
/// and as the request when it is not. Underscores may run freely inside leading zeros and
/// stand alone elsewhere, a fraction is one or more zeros, digits are ASCII, a numeric
/// string holds at most 4300 digits after its leading zeros counting a minus sign, and a
/// code written as a float reads only when it is whole and strictly inside the signed 64-bit
/// range, while one written as an integer reads at any size.
#[test]
fn an_error_code_reads_as_the_sdks_lax_integer_reads_it() {
    let text = |code: &str| Value::String(code.to_owned()).to_string();
    let integer = Ok(Message::Response);
    let not_integer = Ok(Message::Request {
        id: json!(1),
        method: "x".to_owned(),
    });
    let rows: Vec<Row<String, Result<Message, SdkAnswer>>> = vec![
        (
            "underscores in leading zeros",
            text("0__1"),
            integer.clone(),
        ),
        ("underscored zeros only", text("0__0"), integer.clone()),
        (
            "leading zeros then single underscores",
            text("0__1_2"),
            integer.clone(),
        ),
        (
            "an underscored code with a fraction",
            text("1_0.00"),
            integer.clone(),
        ),
        (
            "an underscored zero with a fraction",
            text("0_0.0"),
            integer.clone(),
        ),
        (
            "a signed zero-padded fraction",
            text("-0_1.00"),
            integer.clone(),
        ),
        ("a plus-signed fraction", text("+1.0"), integer.clone()),
        ("no-break space padding", text("\u{a0}7"), integer.clone()),
        (
            "a code beyond 64 bits",
            text("99999999999999999999"),
            integer.clone(),
        ),
        ("4300 digits", text(&"1".repeat(4300)), integer.clone()),
        (
            "4300 digits after a plus",
            text(&format!("+{}", "1".repeat(4300))),
            integer.clone(),
        ),
        (
            "4299 digits after a minus",
            text(&format!("-{}", "1".repeat(4299))),
            integer.clone(),
        ),
        (
            "4299 digits after a minus and leading zeros",
            text(&format!("-{}{}", "0".repeat(100), "1".repeat(4299))),
            integer.clone(),
        ),
        (
            "a trailing underscore after zeros",
            text("0_"),
            not_integer.clone(),
        ),
        (
            "a trailing underscore after zero groups",
            text("0_0_"),
            not_integer.clone(),
        ),
        (
            "an underscore before the point",
            text("0_.0"),
            not_integer.clone(),
        ),
        (
            "a double underscore past the zeros",
            text("0__1__2"),
            not_integer.clone(),
        ),
        ("a double underscore", text("1__0"), not_integer.clone()),
        ("a leading underscore", text("_1"), not_integer.clone()),
        ("a trailing underscore", text("1_"), not_integer.clone()),
        (
            "an underscore after the sign",
            text("-_1"),
            not_integer.clone(),
        ),
        (
            "a point after an underscore",
            text("1_.0"),
            not_integer.clone(),
        ),
        ("a zero ending in a point", text("0."), not_integer.clone()),
        ("a bare fraction", text(".0"), not_integer.clone()),
        (
            "an underscored fraction",
            text("1.0_0"),
            not_integer.clone(),
        ),
        ("two points", text("1.0.0"), not_integer.clone()),
        (
            "a space before the point",
            text("1 .0"),
            not_integer.clone(),
        ),
        ("a space after the sign", text("- 1"), not_integer.clone()),
        ("two signs", text("+-1"), not_integer.clone()),
        ("a fullwidth digit", text("\u{ff11}"), not_integer.clone()),
        ("4301 digits", text(&"1".repeat(4301)), not_integer.clone()),
        (
            "4300 digits after a minus",
            text(&format!("-{}", "1".repeat(4300))),
            not_integer.clone(),
        ),
        (
            "a whole float inside 64 bits",
            "9.2e18".to_owned(),
            integer.clone(),
        ),
        (
            "an integer beyond 64 bits",
            "18446744073709551616".to_owned(),
            integer.clone(),
        ),
        (
            "a whole float past the signed 64-bit range",
            "9.3e18".to_owned(),
            not_integer.clone(),
        ),
        (
            "a float of 2^63",
            "9223372036854775808.0".to_owned(),
            not_integer.clone(),
        ),
        (
            "a float of -2^63",
            "-9223372036854775808.0".to_owned(),
            not_integer.clone(),
        ),
        ("a float of 1e300", "1e300".to_owned(), not_integer.clone()),
    ];
    let (observed, expected) = table(rows, |code| {
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"x","error":{{"code":{code},"message":"m"}}}}"#
        );
        message(body.as_bytes()).map_err(fixed)
    });
    assert_eq!(observed, expected);
}

#[test]
fn the_session_id_check_needs_the_header() {
    let observed = vec![
        ("absent", session_id(&headers(&[]))),
        (
            "present",
            session_id(&headers(&[("mcp-session-id", "abc123")])),
        ),
    ];
    assert_eq!(
        observed,
        vec![("absent", missing_session()), ("present", Verdict::Pass)]
    );
}

/// One request for [`legacy`]: method, headers beyond the defaults, and body.
struct Request {
    method: Method,
    pairs: Vec<(&'static str, &'static str)>,
    drop: &'static [&'static str],
    body: &'static str,
}

impl Request {
    fn post(pairs: &[(&'static str, &'static str)], body: &'static str) -> Self {
        Self {
            method: Method::POST,
            pairs: pairs.to_vec(),
            drop: &[],
            body,
        }
    }

    fn other(method: Method, pairs: &[(&'static str, &'static str)]) -> Self {
        Self {
            method,
            pairs: pairs.to_vec(),
            drop: &["accept", "content-type"],
            body: "",
        }
    }

    /// The defaults (a loopback Host, both media types accepted, a JSON body type) with
    /// this request's pairs replacing a default of the same name.
    fn headers(&self) -> HeaderMap {
        let mut pairs: Vec<(&str, &str)> = vec![
            ("host", "localhost:60887"),
            ("accept", ACCEPT_BOTH),
            ("content-type", JSON),
        ];
        pairs.retain(|(name, _)| {
            !self.drop.contains(name) && !self.pairs.iter().any(|(own, _)| own == name)
        });
        pairs.extend(self.pairs.iter().copied());
        headers(&pairs)
    }
}

const SID: (&str, &str) = ("mcp-session-id", "abc123");

#[test]
fn the_session_transport_checks_run_in_the_sdk_order() {
    let policy = loopback_policy();
    let rows: Vec<(&str, Request, Verdict)> = vec![
        ("initialize", Request::post(&[], INITIALIZE), Verdict::Pass),
        (
            "initialize naming a session",
            Request::post(&[SID], INITIALIZE),
            Verdict::Pass,
        ),
        (
            "text body type before the Host",
            Request::post(
                &[
                    ("content-type", "text/plain"),
                    ("host", "attacker.example.test"),
                ],
                INITIALIZE,
            ),
            bad_content_type(),
        ),
        (
            "Host before the Origin",
            Request::post(
                &[("host", "attacker.example.test"), ("origin", "null")],
                INITIALIZE,
            ),
            bad_host(),
        ),
        (
            "Host before the accept",
            Request::post(
                &[("host", "attacker.example.test"), ("accept", "text/html")],
                INITIALIZE,
            ),
            bad_host(),
        ),
        (
            "Origin before the accept",
            Request::post(&[("origin", "null"), ("accept", "text/html")], INITIALIZE),
            bad_origin(),
        ),
        (
            "accept before the media type",
            Request::post(
                &[
                    ("accept", "text/html"),
                    ("content-type", "application/jsonx"),
                ],
                INITIALIZE,
            ),
            not_acceptable_post(),
        ),
        (
            "media type before the parse",
            Request::post(&[("content-type", "application/jsonx")], "{not json"),
            not_json(),
        ),
        (
            "parse before the session",
            Request::post(&[], "{not json"),
            Verdict::Answer(parse_error()),
        ),
        (
            "validation in a session",
            Request::post(&[SID], BATCH),
            Verdict::Answer(validation_error()),
        ),
        (
            "request without a session",
            Request::post(&[], PING),
            missing_session(),
        ),
        (
            "notification without a session",
            Request::post(&[], NOTIFICATION),
            missing_session(),
        ),
        (
            "response without a session",
            Request::post(&[], RESPONSE),
            missing_session(),
        ),
        (
            "notification in a session",
            Request::post(&[SID], NOTIFICATION),
            accepted(),
        ),
        (
            "response in a session",
            Request::post(&[SID], RESPONSE),
            accepted(),
        ),
        (
            "request in a session",
            Request::post(&[SID], PING),
            Verdict::Pass,
        ),
        (
            "GET without a session",
            Request::other(Method::GET, &[("accept", "text/event-stream")]),
            missing_session(),
        ),
        (
            "GET accepting only JSON",
            Request::other(Method::GET, &[SID, ("accept", "application/json")]),
            not_acceptable_get(),
        ),
        (
            "GET in a session",
            Request::other(Method::GET, &[SID, ("accept", "text/event-stream")]),
            Verdict::Pass,
        ),
        (
            "GET with a text body type",
            Request::other(
                Method::GET,
                &[
                    SID,
                    ("accept", "text/event-stream"),
                    ("content-type", "text/plain"),
                ],
            ),
            Verdict::Pass,
        ),
        (
            "GET to another Host",
            Request::other(Method::GET, &[SID, ("host", "attacker.example.test")]),
            bad_host(),
        ),
        (
            "DELETE without a session",
            Request::other(Method::DELETE, &[]),
            missing_session(),
        ),
        (
            "DELETE in a session",
            Request::other(Method::DELETE, &[SID]),
            Verdict::Pass,
        ),
        (
            "DELETE to another Host",
            Request::other(Method::DELETE, &[SID, ("host", "attacker.example.test")]),
            bad_host(),
        ),
        (
            "PUT",
            Request::other(Method::PUT, &[]),
            method_not_allowed(),
        ),
        (
            "PUT to another Host",
            Request::other(Method::PUT, &[("host", "attacker.example.test")]),
            bad_host(),
        ),
        (
            "PATCH with a text body type",
            Request::other(Method::PATCH, &[("content-type", "text/plain")]),
            method_not_allowed(),
        ),
    ];
    let (observed, expected) = table(rows, |request| {
        fixed_verdict(legacy(
            policy.as_ref(),
            &request.method,
            &request.headers(),
            request.body.as_bytes(),
        ))
    });
    assert_eq!(observed, expected);
}

#[test]
fn off_loopback_the_session_transport_still_checks_the_body_type() {
    let open = policy_at_start("0.0.0.0", &CONFIGURED);
    let rows: Vec<(&str, Request, Verdict)> = vec![
        (
            "another Host and a null Origin",
            Request::post(
                &[("host", "attacker.example.test"), ("origin", "null")],
                INITIALIZE,
            ),
            Verdict::Pass,
        ),
        (
            "a text body type",
            Request::post(
                &[
                    ("host", "attacker.example.test"),
                    ("content-type", "text/plain"),
                ],
                INITIALIZE,
            ),
            bad_content_type(),
        ),
    ];
    let (observed, expected) = table(rows, |request| {
        legacy(
            open.as_ref(),
            &request.method,
            &request.headers(),
            request.body.as_bytes(),
        )
    });
    assert_eq!(observed, expected);
}

/// A fake node-name read that answers `name` and counts its calls.
fn reader<'a>(
    name: Option<&'static str>,
    calls: &'a Cell<u32>,
) -> impl FnMut() -> Option<String> + 'a {
    move || {
        calls.set(calls.get() + 1);
        name.map(str::to_owned)
    }
}

#[test]
fn the_exposed_node_name_is_admitted_with_its_port() {
    let configured = strings(&["configured.example.test"]);
    let with = |host: &str| {
        let mut hosts = configured.clone();
        hosts.push(host.to_owned());
        hosts
    };
    let exposure = |mode, port| Exposure { mode, port };
    let rows: Vec<Row<ExposedRead, Counted<Vec<String>>>> = vec![
        (
            "off",
            (exposure(ExposureMode::Off, 443), Some(NODE)),
            (configured.clone(), 0),
        ),
        (
            "tailnet on 443",
            (exposure(ExposureMode::Tailnet, 443), Some(NODE)),
            (with(NODE), 1),
        ),
        (
            "funnel on 443",
            (exposure(ExposureMode::Funnel, 443), Some(NODE)),
            (with(NODE), 1),
        ),
        (
            "funnel on 8443",
            (exposure(ExposureMode::Funnel, 8443), Some(NODE)),
            (with("tailnode.example.test:8443"), 1),
        ),
        (
            "unreadable name",
            (exposure(ExposureMode::Tailnet, 443), None),
            (configured.clone(), 1),
        ),
    ];
    let (observed, expected) = table(rows, |(exposure, name)| {
        let calls = Cell::new(0);
        let admitted = admitted_hosts(&configured, *exposure, &mut reader(*name, &calls));
        (admitted, calls.get())
    });
    assert_eq!(observed, expected);
}

fn values(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("configuration values are an object, not {other}"),
    }
}

#[test]
fn exposure_and_hosts_are_read_from_the_active_configuration_values() {
    let rows: Vec<Row<Value, (Exposure, Vec<String>)>> = vec![
        (
            "nothing set",
            json!({}),
            (
                Exposure {
                    mode: ExposureMode::Off,
                    port: 443,
                },
                Vec::new(),
            ),
        ),
        (
            "tailnet on 8443 with a host",
            json!({"mcp_exposure.mode": "tailnet", "mcp_exposure.port": 8443, "mcp_allowed_hosts": ["configured.example.test"]}),
            (
                Exposure {
                    mode: ExposureMode::Tailnet,
                    port: 8443,
                },
                strings(&["configured.example.test"]),
            ),
        ),
        (
            "funnel with two hosts",
            json!({"mcp_exposure.mode": "funnel", "mcp_allowed_hosts": ["a.example.test", "b.example.test:*"]}),
            (
                Exposure {
                    mode: ExposureMode::Funnel,
                    port: 443,
                },
                strings(&["a.example.test", "b.example.test:*"]),
            ),
        ),
    ];
    let (observed, expected) = table(rows, |value| {
        let map = values(value.clone());
        (Exposure::from_values(&map), configured_hosts(&map))
    });
    assert_eq!(observed, expected);
}

/// A port Python's exposure model coerces (a numeric string, padded or with a zero
/// fraction, an integral float, a boolean) reads as the port it coerces to. A port that
/// model refuses (a fraction, zero, above 65535) has no Python reading, because the
/// configuration never validates with it, and keeps this port's fallback of 443.
#[test]
fn the_exposure_port_is_read_as_python_coerces_it() {
    let tailnet = |port: u16| Exposure {
        mode: ExposureMode::Tailnet,
        port,
    };
    let rows: Vec<Row<Value, Exposure>> = vec![
        ("an integer port", json!(8443), tailnet(8443)),
        ("a numeric string port", json!("8443"), tailnet(8443)),
        (
            "a padded numeric string port",
            json!(" 8443 "),
            tailnet(8443),
        ),
        (
            "a zero-fraction string port",
            json!("8443.0"),
            tailnet(8443),
        ),
        ("an integral float port", json!(8443.0), tailnet(8443)),
        ("a boolean port", json!(true), tailnet(1)),
        ("a fractional float port", json!(8443.5), tailnet(443)),
        ("a fractional string port", json!("8443.5"), tailnet(443)),
        ("a port above 65535", json!(70000), tailnet(443)),
        ("a zero port", json!(0), tailnet(443)),
    ];
    let (observed, expected) = table(rows, |port| {
        let map = values(json!({"mcp_exposure.mode": "tailnet", "mcp_exposure.port": port}));
        Exposure::from_values(&map)
    });
    assert_eq!(observed, expected);
}

#[test]
fn a_listener_reads_the_node_name_only_for_the_native_mount_with_exposure_on() {
    let exposed =
        json!({"mcp_exposure.mode": "tailnet", "mcp_allowed_hosts": ["configured.example.test"]});
    let rows: Vec<Row<ListenerStart, Counted<Option<Vec<String>>>>> = vec![
        (
            "compiled default, exposed",
            (GatewayMount::Proxy, exposed.clone(), Some(NODE)),
            (None, 0),
        ),
        (
            "native, not exposed",
            (
                GatewayMount::Native,
                json!({"mcp_allowed_hosts": ["configured.example.test"]}),
                Some(NODE),
            ),
            (Some(strings(&["configured.example.test"])), 0),
        ),
        (
            "native, exposed",
            (GatewayMount::Native, exposed.clone(), Some(NODE)),
            (Some(strings(&["configured.example.test", NODE])), 1),
        ),
        (
            "native, funnel on 8443",
            (
                GatewayMount::Native,
                json!({"mcp_exposure.mode": "funnel", "mcp_exposure.port": 8443}),
                Some(NODE),
            ),
            (Some(strings(&["tailnode.example.test:8443"])), 1),
        ),
        (
            "native, exposed, unreadable name",
            (GatewayMount::Native, exposed, None),
            (Some(strings(&["configured.example.test"])), 1),
        ),
    ];
    let (observed, expected) = table(rows, |(mount, value, name)| {
        let calls = Cell::new(0);
        let hosts = listener_hosts(*mount, &values(value.clone()), &mut reader(*name, &calls));
        (hosts, calls.get())
    });
    assert_eq!(observed, expected);
}
