#[path = "common/fake_http.rs"]
mod fake_http;

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fake_http::{FakeHttp, Reply, Request, ticking};
use gobby_comms::adapter::{
    AdapterError, ChannelAdapter, InboundDelivery, InboundMessage, OutboundAttachment,
    OutboundMessage, SecretLookup,
};
use gobby_comms::discord::DiscordAdapter;
use gobby_comms::model::ChannelConfig;
use gobby_comms::platform_http::MAX_RETRY_WAIT;
use gobby_comms::polling::{InboundSink, SinkError};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const TOKEN: &str = "dc1-fixture-bot";
const INTERACTION_TOKEN: &str = "dc1-synthetic-interaction-credential";

struct Secrets;

impl SecretLookup for Secrets {
    fn resolve(&self, name: &str) -> Option<String> {
        (name == "DISCORD_BOT_TOKEN").then(|| TOKEN.to_owned())
    }
}

fn config(token: Option<&str>) -> ChannelConfig {
    let mut config_json = Map::new();
    if let Some(token) = token {
        config_json.insert("bot_token".into(), json!(token));
    }
    ChannelConfig {
        id: Uuid::nil(),
        channel_type: "discord".into(),
        name: "fixture".into(),
        enabled: true,
        config_json,
        webhook_secret: None,
    }
}

fn adapter(fake: &FakeHttp) -> DiscordAdapter {
    let root = fake.root();
    let address = root.strip_prefix("http://").unwrap().parse().unwrap();
    DiscordAdapter::with_loopback(address).unwrap()
}

async fn connected(fake: &FakeHttp) -> DiscordAdapter {
    let adapter = adapter(fake);
    adapter.connect(&config(None), &Secrets).await.unwrap();
    adapter
}

fn outbound(content: &str, content_type: &str) -> OutboundMessage {
    OutboundMessage {
        platform_destination: "channel_123".into(),
        content: content.into(),
        content_type: content_type.into(),
        platform_thread_id: None,
        id: None,
        session_id: None,
        metadata: Map::new(),
    }
}

// Python discord.py:388–528,554–662 at 833b589b, using httpx.MockTransport.
// SHA-256 eaf52124dc7ef40494c041780ec82fed9b468aece63d6da9bb856298d5efb612.
fn oracle() -> Value {
    serde_json::from_str(include_str!("fixtures/discord_rest.json")).unwrap()
}

fn assert_request(request: &Request, frame: &Value) {
    assert_eq!(request.path, frame["path"].as_str().unwrap());
    assert_eq!(request.method, frame["method"].as_str().unwrap());
    assert_eq!(request.header("authorization"), Some("Bot dc1-fixture-bot"));
}

fn assert_json_request(request: &Request, frame: &Value) {
    assert_request(request, frame);
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body, frame["body"]);
}

#[tokio::test]
async fn configuration_and_route_refusals_are_offline() {
    let fake = FakeHttp::serve(vec![Reply::json(&json!({"id": "unexpected"}))]);
    let adapter = adapter(&fake);
    for token in [
        None,
        Some("DISCORD_BOT_TOKEN"),
        Some("$secret:DISCORD_BOT_TOKEN"),
    ] {
        adapter.connect(&config(token), &Secrets).await.unwrap();
    }
    for token in [TOKEN, "$secret:unknown", ""] {
        let result = adapter.connect(&config(Some(token)), &Secrets).await;
        assert!(
            matches!(result, Err(AdapterError::Config(_))),
            "must reject unresolved token"
        );
        assert!(!format!("{result:?}").contains(TOKEN));
    }
    adapter.connect(&config(None), &Secrets).await.unwrap();
    let refusal = Err(AdapterError::Config("invalid Discord destination".into()));
    let mut empty_destination = outbound("Hello Discord", "text");
    empty_destination.platform_destination.clear();
    assert_eq!(adapter.outbound(&empty_destination).await, refusal);

    for route in [
        "..",
        "../escape",
        "segment%2Fchild",
        "a?b",
        "http://example.invalid",
    ] {
        let mut invalid_destination = outbound("Hello Discord", "text");
        invalid_destination.platform_destination = route.into();
        assert_eq!(adapter.outbound(&invalid_destination).await, refusal);

        let mut invalid_thread = outbound("Hello Discord", "text");
        invalid_thread.platform_thread_id = Some(route.into());
        assert_eq!(adapter.outbound(&invalid_thread).await, refusal);
    }
    assert!(DiscordAdapter::with_loopback("192.0.2.1:80".parse().unwrap()).is_err());
    assert!(!format!("{adapter:?}").contains(TOKEN));
    assert!(fake.finish().is_empty());
}

#[tokio::test]
async fn sends_text_and_returns_the_final_id() {
    let fixture = oracle();
    let fake = FakeHttp::serve(vec![
        Reply::json(&json!({"id": fixture["ids"][0]})),
        Reply::json(&json!({"id": "u1"})),
        Reply::json(&json!({"id": fixture["ids"][1]})),
        Reply::Answer(403, Vec::new(), "synthetic-provider-detail".into()),
        Reply::json(&json!({"id": "unexpected-chunk"})),
    ]);
    let adapter = connected(&fake).await;
    let plain = adapter
        .outbound(&outbound("Hello Discord", "text"))
        .await
        .unwrap();
    assert_eq!(plain.as_deref(), fixture["ids"][0].as_str());
    let unicode = format!("{}x", "😀".repeat(2000));
    let markdown = adapter
        .outbound(&outbound(&unicode, "markdown"))
        .await
        .unwrap();
    assert_eq!(markdown.as_deref(), fixture["ids"][1].as_str());
    let failure = adapter
        .outbound(&outbound(&"x".repeat(2500), "text"))
        .await
        .unwrap_err();
    assert!(matches!(failure, AdapterError::Platform(_)));
    assert!(!format!("{failure:?} {failure}").contains("synthetic-provider-detail"));
    let requests = fake.finish();
    assert_eq!(requests.len(), 4);
    for (index, request) in requests[..3].iter().enumerate() {
        assert_json_request(request, &fixture["frames"][index]);
    }
}

#[tokio::test]
async fn validates_and_sends_embeds() {
    let fixture = oracle();
    let fake = FakeHttp::serve(vec![
        Reply::json(&json!({"id": fixture["ids"][2]})),
        Reply::json(&json!({"id": fixture["ids"][3]})),
        Reply::json(&json!({"id": "unexpected"})),
    ]);
    let adapter = connected(&fake).await;
    let mut object = outbound(r#"{"title":"Notice"}"#, "embed");
    object
        .metadata
        .insert("fallback_text".into(), json!("Fallback"));
    assert_eq!(
        adapter.outbound(&object).await.unwrap().as_deref(),
        fixture["ids"][2].as_str()
    );
    let list = outbound(r#"[{"description":"Second"}]"#, "embed");
    assert_eq!(
        adapter.outbound(&list).await.unwrap().as_deref(),
        fixture["ids"][3].as_str()
    );
    for invalid in [
        "{".into(),
        json!([false]).to_string(),
        json!({"title": false}).to_string(),
        json!({"title": "a".repeat(257)}).to_string(),
        json!({"description": "a".repeat(4097)}).to_string(),
        json!({"fields": vec![json!({}); 26]}).to_string(),
    ] {
        assert!(
            adapter
                .outbound(&outbound(&invalid, "embed"))
                .await
                .is_err()
        );
    }
    let requests = fake.finish();
    assert_eq!(requests.len(), 2);
    assert_json_request(&requests[0], &fixture["frames"][3]);
    assert_json_request(&requests[1], &fixture["frames"][4]);
}

#[tokio::test]
async fn uploads_discord_multipart() {
    let fixture = oracle();
    let fake = FakeHttp::serve(vec![
        Reply::json(&json!({"id": fixture["ids"][4]})),
        Reply::json(&json!({})),
        Reply::json(&json!({"id": "unexpected"})),
    ]);
    let adapter = connected(&fake).await;
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("test.txt");
    std::fs::write(&file, "hello").unwrap();
    let attachment = OutboundAttachment {
        filename: "test.txt".into(),
        content_type: "text/plain".into(),
        platform_url: None,
    };
    for (index, caption) in ["Upload", ""].into_iter().enumerate() {
        let id = adapter
            .send_attachment(&outbound(caption, "text"), &attachment, &file)
            .await
            .unwrap();
        assert_eq!(id.as_deref(), fixture["ids"][4 + index].as_str());
    }
    for (filename, mime) in [
        ("test.txt", "not a mime"),
        ("bad\r\nname.txt", "text/plain"),
    ] {
        let invalid = OutboundAttachment {
            filename: filename.into(),
            content_type: mime.into(),
            platform_url: None,
        };
        assert!(
            adapter
                .send_attachment(&outbound("", "text"), &invalid, &file)
                .await
                .is_err()
        );
    }
    let requests = fake.finish();
    assert_eq!(
        requests.len(),
        2,
        "invalid attachments must send zero requests"
    );
    for (index, request) in requests.iter().enumerate() {
        let frame = &fixture["frames"][5 + index];
        assert_request(request, frame);
        let boundary = request
            .header("content-type")
            .unwrap()
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap();
        let raw = std::str::from_utf8(&request.body).unwrap();
        let parts: Vec<_> = raw
            .split(&format!("--{boundary}"))
            .filter_map(|part| part.strip_prefix("\r\n"))
            .map(|part| part.split_once("\r\n\r\n").unwrap())
            .collect();
        assert_eq!(parts.len(), 2);
        let (headers, value) = parts
            .iter()
            .find(|(headers, _)| headers.contains("name=\"payload_json\""))
            .unwrap();
        assert!(!headers.contains("filename="));
        let payload: Value = serde_json::from_str(value.trim_end_matches("\r\n")).unwrap();
        assert_eq!(payload, frame["body"]["payload_json"]);
        let (headers, bytes) = parts
            .iter()
            .find(|(headers, _)| headers.contains("name=\"files[0]\""))
            .unwrap();
        let expected = &frame["body"]["files[0]"];
        assert!(headers.contains(&format!(
            "filename=\"{}\"",
            expected["filename"].as_str().unwrap()
        )));
        assert!(headers.to_ascii_lowercase().contains(&format!(
            "content-type: {}",
            expected["content_type"].as_str().unwrap()
        )));
        let hex: String = bytes
            .trim_end_matches("\r\n")
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(Some(hex.as_str()), expected["bytes_hex"].as_str());
    }
}

#[tokio::test(start_paused = true)]
async fn tracks_and_bounds_route_waits() {
    let fixture = oracle();
    let reset_after = |seconds: u64| {
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        Reply::Answer(
            200,
            vec![
                ("X-RateLimit-Remaining", "0".into()),
                ("X-RateLimit-Reset", (epoch + seconds as f64).to_string()),
            ],
            r#"{"id":"rate-1"}"#.into(),
        )
    };
    let expected = Duration::from_secs_f64(fixture["waits"][0].as_f64().unwrap()).as_secs();
    let fake = FakeHttp::serve(vec![
        reset_after(expected),
        Reply::json(&json!({"id": fixture["ids"][7]})),
        reset_after(600),
        Reply::json(&json!({"id": "after-cap"})),
    ]);
    let adapter = Arc::new(connected(&fake).await);
    let send = |text, thread: Option<&str>| {
        let adapter = Arc::clone(&adapter);
        let mut message = outbound(text, "text");
        message.platform_thread_id = thread.map(str::to_owned);
        ticking(async move { adapter.outbound(&message).await.unwrap() })
    };
    let (first, _) = send("rate", None).await;
    assert_eq!(first.as_deref(), fixture["ids"][6].as_str());
    let (other, other_wait) = send("other", Some("other_thread")).await;
    assert_eq!(other.as_deref(), fixture["ids"][7].as_str());
    assert!(other_wait <= Duration::from_secs(1));
    let (_, ordinary_wait) = send("rate again", None).await;
    assert!(ordinary_wait >= Duration::from_secs(expected - 1));
    assert!(ordinary_wait <= Duration::from_secs(expected + 1));
    let (final_id, capped_wait) = send("after cap", None).await;
    assert_eq!(final_id.as_deref(), Some("after-cap"));
    assert!(capped_wait >= MAX_RETRY_WAIT);
    assert!(capped_wait <= MAX_RETRY_WAIT + Duration::from_secs(1));
    let requests = fake.finish();
    assert_eq!(requests.len(), 4);
    for (index, request) in requests[..3].iter().enumerate() {
        assert_json_request(request, &fixture["frames"][7 + index]);
    }
}

#[derive(Default)]
struct RecordingSink(Mutex<Vec<InboundMessage>>);

impl InboundSink for RecordingSink {
    fn handle_inbound<'a>(
        &'a self,
        _channel_name: &'a str,
        messages: Vec<InboundMessage>,
    ) -> BoxFut<'a, Result<Vec<InboundMessage>, SinkError>> {
        Box::pin(async move {
            self.0.lock().unwrap().extend(messages.iter().cloned());
            Ok(messages)
        })
    }

    fn idle<'a>(&'a self, _channel_name: &'a str) -> BoxFut<'a, Result<(), SinkError>> {
        Box::pin(async { Ok(()) })
    }
}

async fn push(
    adapter: &DiscordAdapter,
    payload: &[u8],
) -> Result<Vec<InboundMessage>, AdapterError> {
    adapter
        .inbound(InboundDelivery::Pushed {
            payload,
            headers: &[],
        })
        .await
}

#[tokio::test]
async fn normalizes_pushed_discord_events() {
    let fixture = oracle();
    let adapter = DiscordAdapter::new();
    let sink = RecordingSink::default();
    let ping = push(&adapter, br#"{"type":1}"#).await.unwrap();
    assert_eq!(
        ping.len(),
        1,
        "Discord PING must produce the interaction challenge"
    );
    assert_eq!(ping[0].content_type, "interaction_ping");
    assert_eq!(
        serde_json::from_str::<Value>(&ping[0].content).unwrap(),
        fixture["ping"]
    );
    assert!(ping[0].sender.is_none() && ping[0].metadata.is_empty());

    let direct = json!({
        "channel_id":"channel_123", "id":"direct", "content":"Direct",
        "data":{"content":"ignore"}, "token":INTERACTION_TOKEN,
        "member":{"user":{"id":"member","username":"Member"}},
        "author":{"id":"author"}, "message_reference":{"channel_id":"reference"},
        "thread":{"id":"thread-id"}
    });
    let batch = push(&adapter, &serde_json::to_vec(&direct).unwrap())
        .await
        .unwrap();
    assert_eq!(batch.len(), 1);
    let message = &batch[0];
    assert_eq!(message.content, "Direct");
    assert_eq!(message.platform_destination, "channel_123");
    assert_eq!(message.platform_message_id.as_deref(), Some("direct"));
    assert_eq!(message.platform_thread_id.as_deref(), Some("thread-id"));
    assert_eq!(message.sender.as_ref().unwrap().platform_user_id, "member");
    assert!(!message.metadata.contains_key("token"));
    sink.handle_inbound("discord", batch).await.unwrap();

    for (index, thread) in [json!({}), json!({"name":"Thread with no ID"})]
        .into_iter()
        .enumerate()
    {
        let nested = json!({
            "channel_id":"channel_123", "id":"", "data":{"id":"nested-id","content":"Nested"},
            "member":{"user":{}}, "author":{"id":"author-id"},
            "thread":thread, "message_reference":{"channel_id":"reference"}
        });
        let batch = push(&adapter, &serde_json::to_vec(&nested).unwrap())
            .await
            .unwrap();
        assert_eq!(batch.len(), 1);
        let expected = &fixture["precedence"][index];
        let sender = batch[0].sender.as_ref().unwrap();
        assert_eq!(
            Some(sender.platform_user_id.as_str()),
            expected["sender"].as_str()
        );
        assert_eq!(
            sender.display_name.as_deref(),
            expected["username"].as_str()
        );
        assert_eq!(
            batch[0].platform_message_id.as_deref(),
            expected["message_id"].as_str()
        );
        assert_eq!(
            batch[0].platform_thread_id.as_deref(),
            expected["thread"].as_str()
        );
    }
    for emoji_id in ["emoji-1", "emoji-2"] {
        let reaction = json!({"t":"MESSAGE_REACTION_ADD", "token":INTERACTION_TOKEN, "d":{
            "channel_id":"channel_123", "message_id":"direct", "user_id":"reactor",
            "emoji":{"id":emoji_id,"name":"same"}, "token":INTERACTION_TOKEN
        }});
        let batch = push(&adapter, &serde_json::to_vec(&reaction).unwrap())
            .await
            .unwrap();
        assert_eq!(batch.len(), 1);
        let message = &batch[0];
        let id = format!("reaction:added:channel_123:direct:reactor:{emoji_id}");
        assert_eq!(message.platform_message_id.as_deref(), Some(id.as_str()));
        assert_eq!(message.content, "same");
        assert_eq!(message.metadata["reaction_target_message_id"], "direct");
        assert_eq!(message.metadata["reaction_action"], "added");
        assert_eq!(
            message.sender.as_ref().unwrap().display_name.as_deref(),
            Some("reactor")
        );
        assert!(!message.metadata.contains_key("token"));
        sink.handle_inbound("discord", batch).await.unwrap();
    }
    let stored = sink.0.into_inner().unwrap();
    assert_eq!(stored.len(), 3);
    for message in stored.iter() {
        let metadata = serde_json::to_string(&message.metadata).unwrap();
        assert!(!metadata.contains("\"token\"") && !metadata.contains(INTERACTION_TOKEN));
    }
    assert!(push(&adapter, br#"{"type":3}"#).await.unwrap().is_empty());
    for malformed in [b"{" as &[u8], b"[]"] {
        assert!(matches!(
            push(&adapter, malformed).await,
            Err(AdapterError::Malformed)
        ));
    }
}
