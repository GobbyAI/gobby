//! Slack outbound message witnesses recorded with Python's in-memory HTTP transport.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gobby_comms::adapter::{AdapterError, ChannelAdapter, OutboundMessage, SecretLookup};
use gobby_comms::model::ChannelConfig;
use gobby_comms::slack::SlackAdapter;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use uuid::Uuid;

#[path = "common/fake_http.rs"]
mod fake_http;

use fake_http::{FakeHttp, Reply, Request, ticking};

struct Secrets;

impl SecretLookup for Secrets {
    fn resolve(&self, name: &str) -> Option<String> {
        (name == "fixture-ref").then(|| "fixture-slack-bearer".to_owned())
    }
}

fn config() -> ChannelConfig {
    ChannelConfig {
        id: Uuid::nil(),
        channel_type: "slack".into(),
        name: "Fixture Slack".into(),
        enabled: true,
        config_json: Map::from_iter([("bot_token".into(), json!("fixture-ref"))]),
        webhook_secret: None,
    }
}

fn message(content: impl Into<String>, kind: &str) -> OutboundMessage {
    OutboundMessage {
        platform_destination: "C12345".into(),
        content: content.into(),
        content_type: kind.into(),
        platform_thread_id: None,
        id: Some("msg_1".into()),
        session_id: None,
        metadata: Map::new(),
    }
}

fn auth_reply() -> Reply {
    Reply::json(&json!({"ok": true, "user_id": "U12345"}))
}

async fn accept_auth(listener: TcpListener) -> TcpStream {
    let (mut connection, _) = listener.accept().await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(connection.read_u8().await.unwrap());
    }
    assert!(head.starts_with(b"POST /api/auth.test HTTP/1.1\r\n"));
    connection
}

fn fixture(name: &str) -> Value {
    let rows: Value = serde_json::from_str(include_str!("fixtures/slack_outbound.json")).unwrap();
    rows.get(name).expect(name).clone()
}

fn assert_requests(name: &str, actual: &[Request]) {
    let recorded = fixture(name);
    let expected = recorded["requests"].as_array().unwrap();
    assert_eq!(actual.len(), expected.len(), "{name}");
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
        let body = if actual.body.is_empty() {
            json!("")
        } else {
            serde_json::from_slice(&actual.body).unwrap()
        };
        assert_eq!(body, expected["body"], "{name}");
    }
}

async fn assert_outbound(name: &str, message: OutboundMessage, replies: Vec<Reply>) {
    let server = FakeHttp::serve(
        std::iter::once(auth_reply())
            .chain(replies)
            .chain([auth_reply()])
            .collect(),
    );
    let adapter = SlackAdapter::for_loopback(&format!("{}/api/", server.root()), None).unwrap();
    adapter
        .connect(&config(), &Secrets)
        .await
        .expect("auth.test");
    let result = adapter.outbound(&message).await;
    let expected = fixture(name);
    if expected.get("error").is_some() {
        let error = result.expect_err(name);
        assert!(!error.to_string().contains("fixture-provider-error-marker"));
    } else {
        assert_eq!(
            result.unwrap().as_deref(),
            expected["result"].as_str(),
            "{name}"
        );
    }
    assert_requests(name, &server.finish());
}

#[tokio::test]
async fn auth_and_lifecycle() {
    let server = FakeHttp::serve(vec![auth_reply(), Reply::json(&json!({"ok": false}))]);
    let adapter = SlackAdapter::for_loopback(&format!("{}/api/", server.root()), None).unwrap();
    let outbound = message("Hello", "text");
    assert!(adapter.outbound(&outbound).await.is_err());
    assert!(adapter.supports_webhooks());
    assert!(!adapter.supports_polling());
    adapter
        .connect(&config(), &Secrets)
        .await
        .expect("auth.test");
    assert!(matches!(
        adapter.connect(&config(), &Secrets).await,
        Err(AdapterError::Config(_))
    ));
    assert!(adapter.outbound(&outbound).await.is_err());
    adapter.disconnect().await.unwrap();
    let requests = server.finish();
    assert_requests("auth_ok", &requests[..1]);
    assert_requests("auth_refused", &requests[1..]);

    let server = FakeHttp::serve(vec![Reply::Answer(401, Vec::new(), String::new())]);
    let adapter = SlackAdapter::for_loopback(&format!("{}/api/", server.root()), None).unwrap();
    assert!(matches!(
        adapter.connect(&config(), &Secrets).await,
        Err(AdapterError::Config(_))
    ));
    assert_requests("auth_http_error", &server.finish());
}

#[tokio::test]
async fn auth_resolves_prefixed_bot_token() {
    let server = FakeHttp::serve(vec![auth_reply(), auth_reply()]);
    let adapter = SlackAdapter::for_loopback(&format!("{}/api/", server.root()), None).unwrap();
    let mut config = config();
    for rejected in ["$secret:", "$secret:missing", "$secret:$secret:fixture-ref"] {
        config
            .config_json
            .insert("bot_token".into(), json!(rejected));
        assert!(matches!(
            adapter.connect(&config, &Secrets).await,
            Err(AdapterError::Config(_))
        ));
    }
    config
        .config_json
        .insert("bot_token".into(), json!("$secret:fixture-ref"));
    adapter
        .connect(&config, &Secrets)
        .await
        .expect("resolve stored name");
    assert_requests("auth_ok", &server.finish());
}

#[tokio::test(start_paused = true)]
async fn auth_deadline_expires_despite_response_progress() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}/api/", listener.local_addr().unwrap());
    let progressed = Arc::new(AtomicUsize::new(0));
    let written = Arc::clone(&progressed);
    let server = tokio::spawn(async move {
        let mut connection = accept_auth(listener).await;
        connection
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 19\r\n\r\n")
            .await
            .unwrap();
        for _ in 0..8 {
            if connection.write_all(b" ").await.is_err() {
                return;
            }
            written.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        let _ = connection.write_all(br#"{"ok":true}"#).await;
    });
    let adapter = Arc::new(SlackAdapter::for_loopback(&root, None).unwrap());
    let connecting = Arc::clone(&adapter);
    let (result, elapsed) =
        ticking(async move { connecting.connect(&config(), &Secrets).await }).await;
    assert!(matches!(result, Err(AdapterError::Transient(_))));
    assert!((Duration::from_secs(29)..=Duration::from_secs(32)).contains(&elapsed));
    assert!(progressed.load(Ordering::Relaxed) >= 4);
    assert!(adapter.outbound(&message("Hello", "text")).await.is_err());
    server.abort();
}

#[tokio::test]
async fn disconnect_invalidates_pending_auth() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}/api/", listener.local_addr().unwrap());
    let (received, pending) = oneshot::channel();
    let (release, permitted) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut connection = accept_auth(listener).await;
        received.send(()).unwrap();
        permitted.await.unwrap();
        connection
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\n{\"ok\":true}")
            .await
            .unwrap();
    });
    let adapter = Arc::new(SlackAdapter::for_loopback(&root, None).unwrap());
    let connecting = Arc::clone(&adapter);
    let mut auth = tokio::spawn(async move { connecting.connect(&config(), &Secrets).await });
    tokio::select! {
        result = &mut auth => panic!("auth returned before response release: {result:?}"),
        seen = tokio::time::timeout(Duration::from_secs(2), pending) => {
            seen.expect("auth request reached server").unwrap();
        }
    }
    adapter.disconnect().await.unwrap();
    release.send(()).unwrap();
    server.await.unwrap();
    let _ = auth.await.unwrap();
    assert!(matches!(
        adapter.outbound(&message("Hello", "text")).await,
        Err(AdapterError::Config(_))
    ));
}

#[tokio::test]
async fn text_and_markdown_chunks() {
    let answer = || Reply::json(&json!({"ok": true, "ts": "123.456"}));
    let no_id = || Reply::json(&json!({"ok": true}));
    assert_outbound("plain", message("Hello", "other"), vec![answer()]).await;
    assert_outbound("empty", message("", "text"), vec![answer()]).await;
    assert_outbound(
        "markdown",
        message("*bold* and _italic_", "markdown"),
        vec![answer()],
    )
    .await;
    let content = format!("{} tail", "é".repeat(3000));
    let mut text = message(&content, "text");
    text.platform_thread_id = Some("thread_1".into());
    assert_outbound("long_text", text, vec![answer(), no_id()]).await;
    assert_outbound(
        "long_markdown",
        message(content, "markdown"),
        vec![no_id(), answer()],
    )
    .await;
}

#[tokio::test]
async fn blocks_and_invalid_payloads() {
    let input = r#"[{"type":"section","text":{"type":"mrkdwn","text":"Hello"}}]"#;
    let answer = || Reply::json(&json!({"ok": true, "ts": "123.456"}));
    for (name, fallback) in [
        ("blocks", Some(json!("Hello fallback"))),
        ("blocks_default", None),
        ("blocks_null", Some(Value::Null)),
    ] {
        let mut outbound = message(input, "blocks");
        if let Some(fallback) = fallback {
            outbound.metadata.insert("fallback_text".into(), fallback);
        }
        assert_outbound(name, outbound, vec![answer()]).await;
    }
    for (name, input) in [
        ("blocks_syntax", "{"),
        ("blocks_object", "{}"),
        ("blocks_missing_type", "[{}]"),
    ] {
        assert_outbound(name, message(input, "blocks"), vec![]).await;
    }
}

#[tokio::test]
async fn refusal_stops_remaining_chunks() {
    assert_outbound(
        "chunk_refused",
        message("x".repeat(9000), "text"),
        vec![
            Reply::json(&json!({"ok": true, "ts": "123.456"})),
            Reply::json(&json!({"ok": false, "error": "fixture-provider-error-marker"})),
        ],
    )
    .await;
}
