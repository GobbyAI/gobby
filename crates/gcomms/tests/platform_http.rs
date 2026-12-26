//! Platform calls. `fixtures/platform_http.json` holds series of answers with what Python's
//! `_retry_request` (`src/gobby/communications/adapters/base.py`) did with them: its waits,
//! the waits its rate-limit callback heard, and how it ended. The other tests make real
//! requests to a server on loopback.

use std::cell::{Cell, RefCell};
use std::fmt::{self, Write as _};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_comms::adapter::AdapterError;
use gobby_comms::platform_http::{
    Answer, Failure, MAX_RETRY_WAIT, PlatformHttp, PlatformHttpError, clean_text, with_retries,
};
use reqwest::Method;
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
use serde_json::{Value, json};
use tokio::time::Instant;

#[path = "common/fake_http.rs"]
mod fake_http;

use fake_http::{FakeHttp, Reply, ticking};

const PLATFORM: &str = "Testchat";
const CREDENTIAL: &str = "Bearer fake-credential";
const IDLE: Duration = Duration::from_secs(30);

fn failed(failure: Failure) -> PlatformHttpError {
    PlatformHttpError {
        platform: PLATFORM,
        failure,
    }
}

fn refused(status: u16) -> PlatformHttpError {
    failed(Failure::Status {
        status,
        retry_after: None,
    })
}

fn client(root: &str) -> PlatformHttp {
    PlatformHttp::new(PLATFORM, root, Some(CREDENTIAL), IDLE)
        .unwrap_or_else(|error| panic!("{error}"))
}

/// httpx's errors as the transport tells them apart.
fn transport_failure(name: &str) -> Failure {
    match name {
        "connect_error" | "connect_timeout" | "pool_timeout" => Failure::Unsent,
        "read_error" => Failure::ReadFailed,
        "read_timeout" => Failure::TimedOut,
        "write_error" | "protocol_error" => Failure::Failed,
        other => panic!("unknown error {other}"),
    }
}

fn scripted(reply: &Value) -> Result<Answer, PlatformHttpError> {
    if let Some(name) = reply["error"].as_str() {
        return Err(failed(transport_failure(name)));
    }
    let mut headers = HeaderMap::new();
    if let Some(wait) = reply["retry_after"].as_str() {
        headers.insert(RETRY_AFTER, HeaderValue::from_str(wait).expect("header"));
    }
    let status = reply["status"].as_u64().expect("status");
    Answer {
        status: u16::try_from(status).expect("status"),
        headers,
        body: Vec::new(),
    }
    .accepted(PLATFORM)
}

#[tokio::test(start_paused = true)]
async fn answers_are_retried_as_in_python() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/platform_http.json")).expect("fixture");
    assert_eq!(cases.len(), 31);
    for case in cases {
        let replies = case["replies"].as_array().expect("replies");
        let next = Cell::new(0);
        let begun = RefCell::new(Vec::new());
        let backoffs = Mutex::new(Vec::new());
        let result = with_retries(
            &|wait| backoffs.lock().expect("backoffs").push(wait.as_secs_f64()),
            || {
                begun.borrow_mut().push(Instant::now());
                let reply = &replies[next.replace(next.get() + 1)];
                async move { scripted(reply) }
            },
        )
        .await;

        let name = &case["name"];
        assert_eq!(next.get(), replies.len(), "attempts of {name}");
        let sleeps: Vec<f64> = begun
            .into_inner()
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).as_secs_f64())
            .collect();
        assert_eq!(json!(sleeps), case["sleeps"], "waits of {name}");
        let backoffs = backoffs.into_inner().expect("backoffs");
        assert_eq!(json!(backoffs), case["backoffs"], "backoffs of {name}");
        let outcome = &case["outcome"];
        match result {
            Ok(answer) => assert_eq!(json!({"status": answer.status}), *outcome, "{name}"),
            Err(PlatformHttpError {
                failure: Failure::Status { status, .. },
                ..
            }) => assert_eq!(json!({"refused": status}), *outcome, "{name}"),
            Err(error) => {
                let expected = outcome["error"].as_str().unwrap_or_else(|| {
                    panic!("{name}: Python ended with {outcome}, Rust with {error:?}")
                });
                assert_eq!(error, failed(transport_failure(expected)), "{name}");
            }
        }
    }
}

#[tokio::test]
async fn a_request_carries_the_credential_and_its_payload() {
    let reply = Reply::Answer(
        201,
        vec![("x-ratelimit-remaining", "3".to_owned())],
        "{\"id\":7}".to_owned(),
    );
    let server = FakeHttp::serve(vec![reply]);
    // Python joins a path to the root with or without its leading slash.
    let answer = client(&format!("{}/api/v10/", server.root()))
        .send_once(Method::PATCH, "/channels/5", |request| {
            request.query(&[("wait", "true")]).json(&json!({"a": "b"}))
        })
        .await
        .expect("answer");
    assert_eq!(answer.status, 201);
    assert_eq!(answer.headers["x-ratelimit-remaining"], "3");
    assert_eq!(answer.json(PLATFORM), Ok(json!({"id": 7})));

    let requests = server.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "PATCH");
    assert_eq!(requests[0].path, "/api/v10/channels/5?wait=true");
    assert_eq!(requests[0].header("authorization"), Some(CREDENTIAL));
    assert_eq!(requests[0].body, b"{\"a\":\"b\"}");
}

#[tokio::test]
async fn a_client_without_a_credential_sends_none() {
    let server = FakeHttp::serve(vec![Reply::json(&json!({}))]);
    PlatformHttp::new(PLATFORM, &server.root(), None, IDLE)
        .unwrap_or_else(|error| panic!("{error}"))
        .send_once(Method::PUT, "upload", |request| request.body("file"))
        .await
        .expect("answer");
    let requests = server.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("authorization"), None);
    assert_eq!(requests[0].body, b"file");
}

#[tokio::test]
async fn a_rate_limited_request_is_sent_again_whole() {
    let limited = Reply::Answer(429, vec![("retry-after", "0.05".to_owned())], String::new());
    let server = FakeHttp::serve(vec![limited, Reply::json(&json!({"ok": true}))]);
    let waits = Mutex::new(Vec::new());
    let answer = client(&server.root())
        .send(
            Method::POST,
            "chat.postMessage",
            &|wait| waits.lock().expect("waits").push(wait),
            |request| request.form(&[("text", "hi")]),
        )
        .await
        .expect("answer");
    assert_eq!(answer.json(PLATFORM), Ok(json!({"ok": true})));
    assert_eq!(*waits.lock().expect("waits"), [Duration::from_millis(50)]);
    let requests = server.finish();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(request.path, "/chat.postMessage");
        assert_eq!(request.header("authorization"), Some(CREDENTIAL));
        assert_eq!(request.body, b"text=hi");
    }
}

/// The text an error can reach a log or a user with.
fn shown(error: &PlatformHttpError) -> String {
    assert!(std::error::Error::source(error).is_none());
    format!("{error} {error:?}")
}

#[tokio::test]
async fn each_way_a_request_fails_is_told_apart_without_its_secrets() {
    let echo = format!("{{\"error\":\"{CREDENTIAL}\"}}");
    let cases = [
        (Reply::Reset, failed(Failure::ReadFailed)),
        (Reply::Raw(""), failed(Failure::Failed)),
        (
            Reply::Raw("HTTP/1.1 200 OK\r\ncontent-length: 50\r\n\r\n{"),
            failed(Failure::Failed),
        ),
        (Reply::Answer(403, Vec::new(), echo), refused(403)),
    ];
    for (reply, expected) in cases {
        let server = FakeHttp::serve(vec![reply]);
        let error = client(&format!("{}/secret-path", server.root()))
            .send_once(Method::POST, "secret-call", |request| request)
            .await
            .expect_err("a failure");
        assert_eq!(error, expected);
        let text = shown(&error);
        assert!(!text.contains("fake-credential"), "{text}");
        assert!(!text.contains("secret-"), "{text}");
        server.finish();
    }

    let closed = TcpListener::bind("127.0.0.1:0").expect("bind");
    let root = format!("http://{}", closed.local_addr().expect("address"));
    drop(closed);
    let error = client(&root)
        .send_once(Method::GET, "secret-call", |request| request)
        .await
        .expect_err("a closed port");
    assert_eq!(error, failed(Failure::Unsent));
    assert!(!shown(&error).contains("127.0.0.1"));
}

#[tokio::test]
async fn the_credential_stays_on_the_platform() {
    let other = FakeHttp::serve(vec![Reply::json(&json!({}))]);
    let redirect = Reply::Answer(307, vec![("location", other.root())], String::new());
    let server = FakeHttp::serve(vec![redirect]);
    let client = client(&format!("{}/api", server.root()));

    let error = client
        .send_once(Method::POST, "call", |request| request)
        .await
        .expect_err("a redirect");
    assert_eq!(error, refused(307));
    // A whole address, with or without its scheme, is refused before anything is sent.
    let host = other.root().replace("http:", "");
    for path in [other.root(), host] {
        let error = client
            .send_once(Method::GET, &path, |request| request)
            .await
            .expect_err(&path);
        assert_eq!(error, failed(Failure::Path), "{path}");
    }

    let requests = server.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/api/call");
    assert_eq!(other.finish().len(), 0);
}

#[tokio::test]
async fn a_path_cannot_climb_out_of_the_root() {
    let server = FakeHttp::serve(vec![Reply::json(&json!({}))]);
    let client = client(&format!("{}/Accounts/mine", server.root()));
    for path in [
        "../other/Messages.json",
        "/../mine-too",
        "a/../../other",
        "%2e%2e/other",
        "..\\other",
        "..",
    ] {
        let error = client
            .send_once(Method::GET, path, |request| request)
            .await
            .expect_err(path);
        assert_eq!(error, failed(Failure::Path), "{path}");
    }
    assert_eq!(server.finish().len(), 0);
}

#[tokio::test]
async fn an_oversized_answer_is_cut_off() {
    let server = FakeHttp::serve(vec![Reply::Oversized]);
    let error = client(&server.root())
        .send_once(Method::GET, "call", |request| request)
        .await
        .expect_err("too much");
    assert_eq!(error, failed(Failure::Failed));
    assert_eq!(server.finish().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_silent_platform_times_out_and_is_not_asked_again() {
    let server = FakeHttp::serve(vec![Reply::Hold, Reply::Hold]);
    let call = client(&server.root());
    let (result, took) = ticking(async move {
        call.send(Method::POST, "call", &|_| {}, |request| request)
            .await
    })
    .await;
    assert_eq!(
        result.expect_err("silence"),
        failed(Failure::TimedOut),
        "after {took:?}"
    );
    assert!(took >= IDLE, "gave up after {took:?}");
    assert!(took <= IDLE + Duration::from_secs(5), "took {took:?}");
    assert_eq!(server.finish().len(), 1);
}

/// Python gives up on a connection that hangs as `ConnectTimeout`, which it retries. A server
/// that never answers the TLS greeting leaves the connection unfinished.
#[tokio::test(start_paused = true)]
async fn a_connection_that_hangs_counts_as_unsent() {
    let server = FakeHttp::serve(vec![Reply::Hold]);
    let call = client(&server.tls_root());
    let (result, took) = ticking(async move {
        call.send_once(Method::POST, "call", |request| request)
            .await
    })
    .await;
    assert_eq!(
        result.expect_err("no connection"),
        failed(Failure::Unsent),
        "after {took:?}"
    );
    assert!(
        took >= IDLE - Duration::from_secs(2),
        "gave up after {took:?}"
    );
    assert!(took <= IDLE + Duration::from_secs(1), "took {took:?}");
    assert_eq!(server.finish().len(), 0);
}

/// Keeps the fields of this crate's log events.
struct Log(Arc<Mutex<String>>);

struct Fields<'a>(&'a mut String);

impl tracing::field::Visit for Fields<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        write!(self.0, "{field}={value:?} ").expect("text");
    }
}

impl tracing::Subscriber for Log {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target().starts_with("gobby_comms")
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut Fields(&mut self.0.lock().expect("log")));
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn a_retry_is_logged_without_secrets() {
    let log = Arc::new(Mutex::new(String::new()));
    // With a single dispatcher alive, tracing asks only the calling thread's default whether an
    // event is wanted, so a parallel test that retries first would turn the event off for all.
    let _second = tracing::Dispatch::new(Log(Arc::default()));
    let _guard = tracing::subscriber::set_default(Log(Arc::clone(&log)));
    let limited = Reply::Answer(
        429,
        vec![("retry-after", "0".to_owned())],
        format!("{{\"error\":\"{CREDENTIAL}\"}}"),
    );
    let server = FakeHttp::serve(vec![limited, Reply::json(&json!({}))]);
    client(&format!("{}/secret-path", server.root()))
        .send(Method::POST, "secret-call", &|_| {}, |request| request)
        .await
        .expect("answer");
    server.finish();

    let text = log.lock().expect("log").clone();
    assert!(
        text.contains("Testchat request failed with HTTP 429"),
        "{text}"
    );
    assert!(!text.contains("fake-credential"), "{text}");
    assert!(!text.contains("secret-"), "{text}");
    assert!(!text.contains("127.0.0.1"), "{text}");
}

#[test]
fn a_client_refuses_what_it_cannot_use() {
    for (root, authorization) in [
        ("https://platform.invalid", "Bearer fake\ncredential"),
        ("platform.invalid/api", CREDENTIAL),
        ("file:///etc", CREDENTIAL),
        ("https://platform.invalid/api?team=1", CREDENTIAL),
        ("https://platform.invalid/api#part", CREDENTIAL),
    ] {
        let error = PlatformHttp::new(PLATFORM, root, Some(authorization), IDLE).err();
        assert_eq!(error, Some(failed(Failure::Client)), "{root}");
    }
}

#[test]
fn an_answer_is_read_by_its_status_and_body() {
    let answer = |status, body: &str| Answer {
        status,
        headers: HeaderMap::new(),
        body: body.as_bytes().to_vec(),
    };
    for status in [199, 300, 304, 404, 500] {
        let error = answer(status, "{}").accepted(PLATFORM).err();
        assert_eq!(error, Some(refused(status)));
    }
    let token = answer(204, "fake-token")
        .accepted(PLATFORM)
        .expect("accepted");
    assert_eq!(token.json(PLATFORM), Err(failed(Failure::NotJson)));
    assert!(!format!("{token:?}").contains("fake-token"));
}

#[test]
fn a_failure_is_transient_when_a_later_call_may_work() {
    for failure in [
        Failure::Unsent,
        Failure::ReadFailed,
        Failure::TimedOut,
        Failure::Failed,
    ] {
        let error = failed(failure);
        let text = error.to_string();
        assert_eq!(AdapterError::from(error), AdapterError::Transient(text));
    }
    for status in [429, 500, 503] {
        let text = format!("Testchat request failed with HTTP {status}");
        assert_eq!(
            AdapterError::from(refused(status)),
            AdapterError::Transient(text)
        );
    }
    for error in [
        refused(302),
        refused(400),
        refused(401),
        failed(Failure::NotJson),
        failed(Failure::Path),
    ] {
        let text = error.to_string();
        assert_eq!(AdapterError::from(error), AdapterError::Platform(text));
    }
    assert_eq!(
        AdapterError::from(failed(Failure::Client)),
        AdapterError::Config("Testchat HTTP client could not be built".to_owned())
    );
}

#[test]
fn platform_text_is_one_short_line_without_secrets() {
    assert_eq!(
        clean_text(
            "bad\r\n\u{1b}[2Jtoken-a\u{85}end\u{2028}line\u{202e}bidi token-b",
            &["token-a", "", "token-b"],
        ),
        "bad   [2J*** end line bidi ***"
    );
    // The secret lies across the cut.
    let text = format!("{}token-a{}", "é".repeat(495), "x".repeat(900));
    assert_eq!(
        clean_text(&text, &["token-a"]),
        format!("{}***xx", "é".repeat(495))
    );
}

#[tokio::test]
async fn a_request_is_sent_by_the_owned_client_to_the_address_it_named() {
    let other = FakeHttp::serve(vec![Reply::json(&json!({}))]);
    let redirect = Reply::Answer(307, vec![("location", other.root())], String::new());
    let server = FakeHttp::serve(vec![redirect]);
    let client = client(&format!("{}/api", server.root()));
    let url = format!("{}/api/call", server.root());

    // A builder from a client that follows redirects is still sent without them.
    let error = client
        .send_once(Method::POST, "call", |_| {
            reqwest::Client::new().post(url.as_str())
        })
        .await
        .expect_err("a redirect");
    assert_eq!(error, refused(307));
    // Shaping cannot move the request elsewhere or name another host.
    for shaped in [
        reqwest::Client::new().post(other.root()),
        reqwest::Client::new().post(format!("{}/api/other", server.root())),
        reqwest::Client::new().post(format!("{url}#part")),
        reqwest::Client::new()
            .post(url.as_str())
            .header("host", "elsewhere.test"),
    ] {
        let error = client
            .send_once(Method::POST, "call", |_| shaped)
            .await
            .expect_err("moved");
        assert_eq!(error, failed(Failure::Path));
    }

    let requests = server.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/api/call");
    assert_eq!(other.finish().len(), 0);
}

#[tokio::test]
async fn a_queried_root_is_called_exactly() {
    let server = FakeHttp::serve(vec![Reply::json(&json!({}))]);
    let upload = PlatformHttp::new(
        PLATFORM,
        &format!("{}/upload/v1?ticket=t1", server.root()),
        None,
        IDLE,
    )
    .unwrap_or_else(|error| panic!("{error}"));
    for path in ["more", "?ticket=t2", "#part"] {
        let error = upload
            .send_once(Method::PUT, path, |request| request)
            .await
            .expect_err(path);
        assert_eq!(error, failed(Failure::Path), "{path}");
    }
    let error = upload
        .send_once(Method::PUT, "", |request| {
            request.query(&[("ticket", "t2")])
        })
        .await
        .expect_err("query added");
    assert_eq!(error, failed(Failure::Path));
    upload
        .send_once(Method::PUT, "", |request| request.body("file"))
        .await
        .expect("answer");

    let requests = server.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/upload/v1?ticket=t1");
    assert_eq!(requests[0].header("authorization"), None);
}

#[test]
fn retry_after_dates_are_read_in_every_http_form() {
    let wait = |value: &str| {
        let answer = Answer {
            status: 429,
            headers: HeaderMap::from_iter([(
                RETRY_AFTER,
                HeaderValue::from_str(value).expect("header"),
            )]),
            body: Vec::new(),
        };
        match answer.accepted(PLATFORM) {
            Err(PlatformHttpError {
                failure: Failure::Status { retry_after, .. },
                ..
            }) => retry_after,
            other => panic!("{value}: {other:?}"),
        }
    };
    // Past dates wait nothing; Python reads a date without a zone as UTC.
    for past in [
        "Sun, 06 Nov 1994 08:49:37 GMT",
        "Sun, 06 Nov 1994 08:49:37",
        "Sunday, 06-Nov-94 08:49:37 GMT",
        "Sun Nov  6 08:49:37 1994",
    ] {
        assert_eq!(wait(past), Some(Duration::ZERO), "{past}");
    }
    assert_eq!(wait("Fri, 01 Jan 2100 00:00:00"), Some(MAX_RETRY_WAIT));
    assert_eq!(wait("soon"), None);
}
