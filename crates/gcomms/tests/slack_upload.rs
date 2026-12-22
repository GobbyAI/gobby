//! Slack's external upload wire contract, with an independent loopback media server.

use std::fmt::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_comms::adapter::{
    AdapterError, ChannelAdapter, OutboundAttachment, OutboundMessage, SecretLookup,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::slack::SlackAdapter;
use serde_json::{Map, Value, json};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use uuid::Uuid;

#[path = "common/fake_http.rs"]
mod fake_http;

use fake_http::{FakeHttp, Reply, Request, ticking};

const QUERY_MARKER: &str = "fixture-url-marker";
const RESPONSE_MARKER: &str = "fixture-provider-error-marker";
const CREDENTIAL: &str = "fixture-slack-bearer";
const UPLOAD_PATH: &str = "/upload/v1/fixture?example=fixture-url-marker";

#[derive(Clone, Default)]
struct CapturedTracing(Arc<Mutex<String>>);

impl Visit for CapturedTracing {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        writeln!(self.0.lock().unwrap(), "{}={value:?}", field.name()).unwrap();
    }
}

impl Subscriber for CapturedTracing {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, attributes: &Attributes<'_>) -> Id {
        attributes.record(&mut self.clone());
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, fields: &Record<'_>) {
        fields.record(&mut self.clone());
    }

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        event.record(&mut self.clone());
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

struct Secrets;

impl SecretLookup for Secrets {
    fn resolve(&self, name: &str) -> Option<String> {
        (name == "fixture-ref").then(|| CREDENTIAL.to_owned())
    }
}

fn auth_reply() -> Reply {
    Reply::json(&json!({"ok": true, "user_id": "U12345"}))
}

fn allocation(url: &str) -> Reply {
    Reply::json(&json!({"ok": true, "upload_url": url, "file_id": "F123456"}))
}

fn completion(shares: &str) -> Reply {
    // Keep the response map's order. A JSON Value may sort its object keys.
    Reply::Answer(
        200,
        vec![("content-type", "application/json".into())],
        format!(r#"{{"ok":true,"files":[{{"id":"F123456","shares":{shares}}}]}}"#),
    )
}

fn named_shares() -> &'static str {
    r#"{"public":{"C12345":[{"ts":"111.222"}]},"private":{"C12345":[{"ts":"333.444"}]}}"#
}

fn file() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("test.txt"), b"file-content-bytes").unwrap();
    dir
}

async fn connect(server: &FakeHttp, upload_root: Option<&str>) -> SlackAdapter {
    let adapter =
        SlackAdapter::for_loopback(&format!("{}/api/", server.root()), upload_root).unwrap();
    let config = ChannelConfig {
        id: Uuid::nil(),
        channel_type: "slack".into(),
        name: "Fixture Slack".into(),
        enabled: true,
        config_json: Map::from_iter([("bot_token".into(), json!("fixture-ref"))]),
        webhook_secret: None,
    };
    adapter.connect(&config, &Secrets).await.expect("auth.test");
    adapter
}

async fn send_file(
    adapter: &SlackAdapter,
    root: &Path,
    comment: &str,
    thread: Option<&str>,
) -> Result<Option<String>, AdapterError> {
    let message = OutboundMessage {
        platform_destination: "C12345".into(),
        content: comment.into(),
        content_type: "text".into(),
        platform_thread_id: thread.map(str::to_owned),
        id: Some("msg_1".into()),
        session_id: None,
        metadata: Map::new(),
    };
    let attachment = OutboundAttachment {
        filename: "test.txt".into(),
        content_type: "text/plain".into(),
        platform_url: None,
    };
    let bytes = std::fs::read(root.join("test.txt")).expect("the fixture file");
    adapter.send_attachment(&message, &attachment, &bytes).await
}

fn fixture(name: &str) -> Value {
    let rows: Value = serde_json::from_str(include_str!("fixtures/slack_outbound.json")).unwrap();
    rows.get(name).expect(name).clone()
}

fn assert_wire(name: &str, api: &[Request], media: &[Request]) {
    let row = fixture(name);
    let recorded = row["requests"].as_array().unwrap();
    for (host, actual) in [("slack.com", api), ("files.slack.com", media)] {
        let expected: Vec<_> = recorded.iter().filter(|r| r["host"] == host).collect();
        assert_eq!(actual.len(), expected.len(), "{name}: {host}");
        for (actual, expected) in actual.iter().zip(expected) {
            assert_eq!(
                actual.method,
                expected["method"].as_str().unwrap(),
                "{name}"
            );
            assert_eq!(actual.path, expected["path"].as_str().unwrap(), "{name}");
            assert_eq!(
                actual.header("authorization"),
                expected["authorization"].as_str()
            );
            assert_eq!(
                actual.header("content-type"),
                expected["content_type"].as_str()
            );
            if host == "files.slack.com" {
                assert!(actual.header("cookie").is_none());
            }
            let body = if actual.header("content-type") == Some("application/x-www-form-urlencoded")
            {
                Value::Object(
                    form_urlencoded::parse(&actual.body)
                        .map(|(key, value)| {
                            let value = if key == "files" {
                                serde_json::from_str(&value).unwrap()
                            } else {
                                json!(value)
                            };
                            (key.into_owned(), value)
                        })
                        .collect(),
                )
            } else {
                json!(std::str::from_utf8(&actual.body).unwrap())
            };
            assert_eq!(body, expected["body"], "{name}");
        }
    }
}

fn assert_redacted(error: AdapterError) {
    let text = format!("{error:?} {error}");
    assert_no_markers(&text);
}

fn assert_no_markers(text: &str) {
    for marker in [QUERY_MARKER, RESPONSE_MARKER, CREDENTIAL] {
        assert!(
            !text.contains(marker),
            "diagnostic disclosed a sensitive fixture value"
        );
    }
}

#[tokio::test]
async fn upload_three_step_wire() {
    let file = file();
    for (name, complete, comment, thread) in [
        (
            "upload",
            completion(named_shares()),
            "Here's the file",
            Some("thread_1"),
        ),
        (
            "upload_no_shares",
            Reply::json(&json!({"ok": true})),
            "",
            None,
        ),
        (
            "upload_ts_missing",
            completion(r#"{"public":{"C12345":[{}]}}"#),
            "",
            None,
        ),
        (
            "upload_ts_null",
            completion(r#"{"public":{"C12345":[{"ts":null}]}}"#),
            "",
            None,
        ),
        (
            "upload_ts_number",
            completion(r#"{"public":{"C12345":[{"ts":123}]}}"#),
            "",
            None,
        ),
    ] {
        let media = FakeHttp::serve(vec![Reply::Answer(200, Vec::new(), String::new())]);
        let media_root = media.root();
        let api = FakeHttp::serve(vec![
            auth_reply(),
            allocation(&format!("{media_root}{UPLOAD_PATH}")),
            complete,
        ]);
        let adapter = connect(&api, Some(&media_root)).await;
        let result = send_file(&adapter, file.path(), comment, thread)
            .await
            .unwrap();
        assert_eq!(
            result.as_deref(),
            fixture(name)["result"].as_str(),
            "{name}"
        );
        assert_wire(name, &api.finish(), &media.finish());
    }
}

#[tokio::test(start_paused = true)]
async fn upload_retries_only_the_put_with_http_date() {
    let later = chrono::Utc::now() + chrono::TimeDelta::seconds(15);
    let media = FakeHttp::serve(vec![
        Reply::Answer(
            429,
            vec![(
                "retry-after",
                later.format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
            )],
            String::new(),
        ),
        Reply::Answer(200, Vec::new(), String::new()),
    ]);
    let media_root = media.root();
    let api = FakeHttp::serve(vec![
        auth_reply(),
        allocation(&format!("{media_root}{UPLOAD_PATH}")),
        completion(named_shares()),
    ]);
    let file = file();
    let (result, took) = ticking(async move {
        let adapter = connect(&api, Some(&media_root)).await;
        let result = send_file(&adapter, file.path(), "", None).await;
        (result, api.finish())
    })
    .await;
    let (result, api) = result;
    assert_eq!(
        result.unwrap().as_deref(),
        fixture("upload_retry_date")["result"].as_str()
    );
    assert!(
        took >= Duration::from_secs(12),
        "ignored date Retry-After: {took:?}"
    );
    assert_wire("upload_retry_date", &api, &media.finish());
}

#[tokio::test]
async fn upload_stops_on_failure() {
    let captured = CapturedTracing::default();
    let _subscriber = tracing::subscriber::set_default(captured.clone());
    let file = file();
    let refusal = || Reply::json(&json!({"ok": false, "error": RESPONSE_MARKER}));
    for (name, status, complete) in [
        ("upload_refused", None, false),
        ("upload_put_rejected", Some(403), false),
        ("upload_completion_refused", Some(200), true),
    ] {
        let media = FakeHttp::serve(vec![Reply::Answer(
            status.unwrap_or(200),
            Vec::new(),
            RESPONSE_MARKER.into(),
        )]);
        let media_root = media.root();
        let allocate = if status.is_some() {
            allocation(&format!("{media_root}{UPLOAD_PATH}"))
        } else {
            refusal()
        };
        let mut replies = vec![auth_reply(), allocate];
        if complete {
            replies.push(refusal());
        }
        replies.push(completion(named_shares()));
        let api = FakeHttp::serve(replies);
        let adapter = connect(&api, Some(&media_root)).await;
        assert_redacted(
            send_file(&adapter, file.path(), "", None)
                .await
                .expect_err(name),
        );
        assert_wire(name, &api.finish(), &media.finish());
    }

    let media = FakeHttp::serve(vec![
        Reply::Reset,
        Reply::Answer(200, Vec::new(), String::new()),
    ]);
    let media_root = media.root();
    let api = FakeHttp::serve(vec![
        auth_reply(),
        allocation(&format!("{media_root}{UPLOAD_PATH}")),
        completion(named_shares()),
    ]);
    let adapter = connect(&api, Some(&media_root)).await;
    assert_redacted(
        send_file(&adapter, file.path(), "", None)
            .await
            .unwrap_err(),
    );
    assert_eq!(api.finish().len(), 2);
    assert!(media.finish().is_empty());
    assert_no_markers(&captured.0.lock().unwrap());
}

#[test]
fn upload_production_origin_policy() {
    for allowed in [
        "https://files.slack.com/upload",
        "https://files.slack.com:443/upload?example=fixture-url-marker",
    ] {
        SlackAdapter::validate_upload_url(allowed).expect("authorized Slack upload origin");
    }
    for rejected in [
        "http://files.slack.com/upload",
        "https://files.slack.com:444/upload",
        "https://other.invalid/upload",
        "https://files.slack.com.invalid/upload",
        "https://fixture-url-marker@files.slack.com/upload",
        "https://files.slack.com/upload#fixture-url-marker",
    ] {
        assert_redacted(SlackAdapter::validate_upload_url(rejected).unwrap_err());
    }
}

#[tokio::test]
async fn upload_origin_and_redirect_policy() {
    let captured = CapturedTracing::default();
    let _subscriber = tracing::subscriber::set_default(captured.clone());
    let file = file();
    let target = FakeHttp::serve(vec![Reply::Answer(200, Vec::new(), String::new())]);
    let target_url = format!("{}{UPLOAD_PATH}", target.root());
    let media = FakeHttp::serve(vec![Reply::Answer(
        307,
        vec![("location", target_url.clone())],
        String::new(),
    )]);
    let media_root = media.root();
    for candidate in [target_url, format!("{media_root}{UPLOAD_PATH}")] {
        let api = FakeHttp::serve(vec![
            auth_reply(),
            allocation(&candidate),
            completion(named_shares()),
        ]);
        let adapter = connect(&api, Some(&media_root)).await;
        assert_redacted(
            send_file(&adapter, file.path(), "", None)
                .await
                .unwrap_err(),
        );
        assert_eq!(api.finish().len(), 2);
    }
    let requests = media.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, UPLOAD_PATH);
    assert!(requests[0].header("authorization").is_none());
    assert!(target.finish().is_empty());
    assert_no_markers(&captured.0.lock().unwrap());
}
