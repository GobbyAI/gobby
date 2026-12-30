//! The Telegram adapter against a loopback Bot API. `fixtures/telegram_adapter.json` holds
//! channel settings, the answers the Bot API gave and what Python's `TelegramAdapter` did:
//! the calls it made, what each step returned or the kind of failure, and the settings it
//! stored. Nothing here reaches Telegram; the fake listens on 127.0.0.1 only.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use gobby_comms::adapter::{
    AdapterError, ChannelAdapter, InboundDelivery, InboundMessage, OutboundMessage, SecretLookup,
};
use gobby_comms::commands::telegram_bot_commands;
use gobby_comms::model::ChannelConfig;
use gobby_comms::telegram_adapter::{ChannelConfigWriter, TELEGRAM_API_ROOT, TelegramAdapter};
use gobby_comms::telegram_http::{TelegramHttp, TelegramHttpError};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const TOKEN: &str = "123:fake-token";

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/telegram_adapter.json")).expect("fixture")
}

/// What the fake Bot API heard: `[method, body]`, with the token checked and left out of
/// the path.
type Heard = Arc<Mutex<Vec<Value>>>;

/// Answers each request with the next of `answers`, then stops listening.
fn serve(answers: Vec<(u16, Value)>, delay: Duration) -> (String, Heard) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let root = format!("http://{}", listener.local_addr().expect("address"));
    let heard = Heard::default();
    let record = Arc::clone(&heard);
    thread::spawn(move || {
        for (status, answer) in answers {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let (path, body) = read_request(&mut stream);
            let method = path
                .strip_prefix(&format!("/bot{TOKEN}/"))
                .map_or_else(|| "<unexpected path>".to_owned(), str::to_owned);
            record.lock().expect("record").push(json!([method, body]));
            thread::sleep(delay);
            let text = answer.to_string();
            let reply = format!(
                "HTTP/1.1 {status} Answer\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{text}",
                text.len()
            );
            drop(stream.write_all(reply.as_bytes()));
        }
    });
    (root, heard)
}

/// The request's path and its JSON body, or `null` without one.
fn read_request(stream: &mut TcpStream) -> (String, Value) {
    let mut request = Vec::new();
    let mut part = [0; 4096];
    loop {
        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&request[..end]).into_owned();
            let length: usize = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse()
                        .ok()
                })
                .unwrap_or(0);
            let body = &request[end + 4..];
            if body.len() >= length {
                let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
                let body = serde_json::from_slice(&body[..length]).unwrap_or(Value::Null);
                return (path, body);
            }
        }
        let read = stream.read(&mut part).unwrap_or(0);
        if read == 0 {
            return (String::new(), Value::Null);
        }
        request.extend_from_slice(&part[..read]);
    }
}

fn callbacks_hidden(value: Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .into_iter()
                .map(|(key, item)| match (key.as_str(), &item) {
                    ("callback_data", Value::String(data)) if data.starts_with("gobby:") => {
                        (key, json!("<callback>"))
                    }
                    _ => (key, callbacks_hidden(item)),
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(callbacks_hidden).collect()),
        other => other,
    }
}

struct Secrets(Map<String, Value>);

impl SecretLookup for Secrets {
    fn resolve(&self, name: &str) -> Option<String> {
        self.0.get(name)?.as_str().map(str::to_owned)
    }
}

/// Records each stored setting, or refuses with `refusal`.
#[derive(Default)]
struct Writer {
    writes: Mutex<Vec<Value>>,
    refusal: Option<AdapterError>,
}

impl ChannelConfigWriter for Writer {
    fn update<'a>(
        &'a self,
        _channel_id: Uuid,
        values: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            if let Some(refusal) = &self.refusal {
                return Err(refusal.clone());
            }
            self.writes
                .lock()
                .expect("writes")
                .push(Value::Object(values));
            Ok(())
        })
    }
}

fn channel(spec: &Value) -> ChannelConfig {
    ChannelConfig {
        id: Uuid::nil(),
        channel_type: "telegram".to_owned(),
        name: spec["name"].as_str().expect("name").to_owned(),
        enabled: true,
        config_json: spec["config_json"].as_object().expect("config").clone(),
        webhook_secret: spec["webhook_secret"].as_str().map(str::to_owned),
    }
}

fn answers(case: &Value) -> Vec<(u16, Value)> {
    case["answers"]
        .as_array()
        .expect("answers")
        .iter()
        .map(|answer| {
            let status = answer[0].as_u64().expect("status");
            (u16::try_from(status).expect("status"), answer[1].clone())
        })
        .collect()
}

fn kind(error: &AdapterError) -> &'static str {
    match error {
        AdapterError::Config(_) => "config",
        AdapterError::Platform(_) => "platform",
        AdapterError::Transient(_) => "transient",
        AdapterError::Malformed => "malformed",
        AdapterError::Unsupported => "unsupported",
    }
}

/// A step's outcome as the fixture writes it; no failure may show the token.
fn outcome<T>(got: Result<T, AdapterError>, shown: impl FnOnce(T) -> Value) -> Value {
    match got {
        Ok(value) => json!({"ok": shown(value)}),
        Err(error) => {
            assert!(!error.to_string().contains("fake-token"), "{error}");
            json!({"error": kind(&error)})
        }
    }
}

fn summary(messages: &[InboundMessage]) -> Value {
    messages
        .iter()
        .map(|message| {
            json!({
                "content": message.content,
                "platform_message_id": message.platform_message_id,
                "telegram_update_id": message.metadata.get("telegram_update_id"),
                "mentioned": message.metadata.get("mentioned"),
            })
        })
        .collect()
}

fn stored(metadata: &Value) -> InboundMessage {
    InboundMessage {
        content: String::new(),
        content_type: "text".to_owned(),
        platform_message_id: None,
        platform_thread_id: None,
        platform_destination: String::new(),
        sender: None,
        attachments: Vec::new(),
        metadata: metadata.as_object().expect("metadata").clone(),
    }
}

fn outbound(spec: &Value) -> OutboundMessage {
    let text = |key: &str| spec[key].as_str().map(str::to_owned);
    OutboundMessage {
        platform_destination: text("destination").expect("destination"),
        content: text("content").expect("content"),
        content_type: "text".to_owned(),
        platform_thread_id: text("thread"),
        id: text("id").filter(|id| !id.is_empty()),
        session_id: text("session_id"),
        metadata: spec["metadata"].as_object().cloned().unwrap_or_default(),
    }
}

fn headers(spec: &Value) -> Vec<(String, String)> {
    spec.as_array()
        .expect("headers")
        .iter()
        .map(|pair| {
            let part = |index: usize| pair[index].as_str().expect("header").to_owned();
            (part(0), part(1))
        })
        .collect()
}

/// Runs a fixture case's steps and returns what the fixture's `expected` records.
async fn run(case: &Value) -> Value {
    let (root, heard) = serve(answers(case), Duration::ZERO);
    let writer = Arc::new(Writer::default());
    let adapter = TelegramAdapter::with_api_root(&root, Arc::clone(&writer) as _);
    let channel = channel(&case["channel"]);
    let secrets = Secrets(case["secrets"].as_object().cloned().unwrap_or_default());
    let mut polled = Vec::new();
    let mut results = Vec::new();
    for step in case["steps"].as_array().expect("steps") {
        let result = match step["op"].as_str().expect("op") {
            "connect" => outcome(adapter.connect(&channel, &secrets).await, |()| Value::Null),
            "poll" => outcome(adapter.inbound(InboundDelivery::Poll).await, |messages| {
                let shown = summary(&messages);
                polled = messages;
                shown
            }),
            "ack" => {
                let chosen: Result<Vec<InboundMessage>, Value> = match step.get("from_poll") {
                    Some(indexes) => indexes
                        .as_array()
                        .expect("indexes")
                        .iter()
                        .map(|index| {
                            let wanted = index.as_u64().expect("index");
                            usize::try_from(wanted)
                                .ok()
                                .and_then(|at| polled.get(at).cloned())
                                .ok_or_else(|| json!({"missing_poll_message": wanted}))
                        })
                        .collect(),
                    None => Ok(step["messages"]
                        .as_array()
                        .expect("messages")
                        .iter()
                        .map(stored)
                        .collect()),
                };
                match chosen {
                    Ok(chosen) => outcome(adapter.acknowledge(&chosen).await, |()| Value::Null),
                    Err(missing) => missing,
                }
            }
            "send" => outcome(adapter.outbound(&outbound(&step["message"])).await, |id| {
                json!(id)
            }),
            "push" => {
                let payload = serde_json::to_vec(&step["body"]).expect("body");
                let headers = headers(&step["headers"]);
                let delivery = InboundDelivery::Pushed {
                    payload: &payload,
                    headers: &headers,
                };
                outcome(adapter.inbound(delivery).await, |messages| {
                    summary(&messages)
                })
            }
            "disconnect" => outcome(adapter.disconnect().await, |()| Value::Null),
            other => panic!("unknown step {other}"),
        };
        results.push(result);
    }
    let requests = callbacks_hidden(Value::Array(heard.lock().expect("heard").clone()));
    let writes = writer.writes.lock().expect("writes").clone();
    json!({"requests": requests, "results": results, "writes": writes})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_adapter_does_what_python_did() {
    let fixture = fixture();
    assert_eq!(fixture["token"], TOKEN);
    let cases = fixture["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 27);
    let mut differing = Vec::new();
    for case in cases {
        let got = run(case).await;
        if got != case["expected"] {
            differing.push(format!(
                "{}:\n  python {}\n  rust   {got}",
                case["name"], case["expected"]
            ));
        }
    }
    assert!(differing.is_empty(), "{}", differing.join("\n"));
}

#[test]
fn the_bot_commands_are_pythons() {
    assert_eq!(telegram_bot_commands(), fixture()["commands"]);
}

#[test]
fn telegram_is_both_pushed_and_polled() {
    let adapter = TelegramAdapter::new(Arc::new(Writer::default()));
    assert!(adapter.supports_webhooks());
    assert!(adapter.supports_polling());
    assert_eq!(TELEGRAM_API_ROOT, "https://api.telegram.org");
}

fn connected_case(
    config: Value,
    webhook_secret: Option<&str>,
) -> (ChannelConfig, Vec<(u16, Value)>) {
    let mut config_json = json!({"bot_token": TOKEN});
    config_json
        .as_object_mut()
        .expect("config")
        .extend(config.as_object().expect("extra").clone());
    let channel = channel(&json!({
        "name": "tg",
        "config_json": config_json,
        "webhook_secret": webhook_secret,
    }));
    let me = json!({"ok": true, "result": {"id": 99, "username": "gobbybot"}});
    let done = json!({"ok": true, "result": true});
    (channel, vec![(200, me), (200, done.clone()), (200, done)])
}

#[tokio::test]
async fn connect_refuses_a_plaintext_webhook_setting_before_network_io() -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let root = format!("http://{}", listener.local_addr()?);
    let (channel, _) = connected_case(
        json!({"webhook_base_url": "https://hooks.test"}),
        Some("fixture-setting"),
    );
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(Writer::default()));
    let secrets = Secrets(Map::new());
    let result = tokio::select! {
        biased;
        accepted = listener.accept() => {
            drop(accepted?);
            panic!("connect contacted the Bot API before rejecting the webhook setting");
        }
        result = adapter.connect(&channel, &secrets) => result,
    };
    assert!(
        matches!(&result, Err(AdapterError::Config(text))
            if text == "Telegram webhook secret must be a secret-store reference"),
        "connect must refuse the configured value with a fixed configuration error"
    );
    Ok(())
}

#[tokio::test]
async fn native_connect_requires_a_resolvable_webhook_reference() -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let root = format!("http://{}", listener.local_addr()?);
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(Writer::default()));
    let secrets = Secrets(Map::from_iter([("empty".into(), json!(""))]));
    let syntax_error = "Telegram webhook secret must be a secret-store reference";
    let resolution_error = "Could not resolve Telegram webhook secret";
    for (setting, expected) in [
        ("", syntax_error),
        ("$secret:", syntax_error),
        ("$secret:  ", syntax_error),
        ("$secret:missing", resolution_error),
        ("$secret:empty", resolution_error),
    ] {
        let (channel, _) = connected_case(
            json!({"webhook_base_url": "https://hooks.test"}),
            Some(setting),
        );
        let result = tokio::select! {
            biased;
            accepted = listener.accept() => {
                drop(accepted?);
                panic!("native connect contacted the Bot API before rejecting the webhook setting");
            }
            result = adapter.connect_native(&channel, &secrets) => result,
        };
        assert!(matches!(result, Err(AdapterError::Config(text)) if text == expected));
    }
    Ok(())
}

/// Difference from Python: a `$secret:` webhook secret is resolved before Telegram is told
/// it, as the webhook check resolves it. Python sends the reference itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_secret_reference_is_resolved() {
    let (channel, answers) = connected_case(
        json!({"webhook_base_url": "https://hooks.test"}),
        Some("$secret:hook"),
    );
    let (root, heard) = serve(answers, Duration::ZERO);
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(Writer::default()));
    let secrets = Secrets(
        json!({"hook": "hooksecret"})
            .as_object()
            .cloned()
            .expect("secrets"),
    );
    adapter.connect(&channel, &secrets).await.expect("connect");
    let heard = heard.lock().expect("heard").clone();
    assert_eq!(heard[2][0], "setWebhook");
    assert_eq!(heard[2][1]["secret_token"], "hooksecret");

    let body = serde_json::to_vec(&json!({
        "update_id": 3,
        "message": {"message_id": 1, "chat": {"id": 1, "type": "private"}, "text": "hi"},
    }))
    .expect("body");
    let pushed = |secret: &str| {
        vec![(
            "x-telegram-bot-api-secret-token".to_owned(),
            secret.to_owned(),
        )]
    };
    let right = pushed("hooksecret");
    let messages = adapter
        .inbound(InboundDelivery::Pushed {
            payload: &body,
            headers: &right,
        })
        .await
        .expect("verified push");
    assert_eq!(messages.len(), 1);
    let reference = pushed("$secret:hook");
    let refused = adapter
        .inbound(InboundDelivery::Pushed {
            payload: &body,
            headers: &reference,
        })
        .await;
    assert!(
        matches!(refused, Err(AdapterError::Config(_))),
        "{refused:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_without_a_webhook_secret_is_refused() {
    let (channel, answers) = connected_case(json!({}), None);
    let (root, _heard) = serve(answers, Duration::ZERO);
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(Writer::default()));
    adapter
        .connect(&channel, &Secrets(Map::new()))
        .await
        .expect("connect");
    let empty = vec![("x-telegram-bot-api-secret-token".to_owned(), String::new())];
    let refused = adapter
        .inbound(InboundDelivery::Pushed {
            payload: b"{}",
            headers: &empty,
        })
        .await;
    assert!(
        matches!(refused, Err(AdapterError::Config(_))),
        "{refused:?}"
    );
}

/// Channel configuration cannot send the adapter anywhere but the root it was built with.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configuration_cannot_move_the_api_root() {
    let elsewhere = "http://127.0.0.1:9";
    let (channel, answers) = connected_case(
        json!({
            "api_root": elsewhere,
            "api_base": elsewhere,
            "base_url": elsewhere,
            "TELEGRAM_API_ROOT": elsewhere,
        }),
        None,
    );
    let (root, heard) = serve(answers, Duration::ZERO);
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(Writer::default()));
    adapter
        .connect(&channel, &Secrets(Map::new()))
        .await
        .expect("connect");
    let methods: Vec<Value> = heard
        .lock()
        .expect("heard")
        .iter()
        .map(|r| r[0].clone())
        .collect();
    assert_eq!(
        methods,
        [
            json!("getMe"),
            json!("setMyCommands"),
            json!("deleteWebhook")
        ]
    );
}

/// Difference from Python: Telegram's description in a refused send is one cleaned line
/// without the token, as for every other Telegram failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_send_shows_a_clean_description() {
    let (channel, mut answers) = connected_case(json!({}), None);
    answers.push((
        200,
        json!({"ok": false, "description": "chat bot123:fake-token\u{2028}gone"}),
    ));
    let (root, _heard) = serve(answers, Duration::ZERO);
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(Writer::default()));
    adapter
        .connect(&channel, &Secrets(Map::new()))
        .await
        .expect("connect");
    let refused = adapter
        .outbound(&outbound(&json!({"destination": "123", "content": "hi"})))
        .await
        .expect_err("refused");
    let shown = refused.to_string();
    assert!(matches!(refused, AdapterError::Platform(_)), "{shown}");
    assert!(shown.contains("chat"), "{shown}");
    assert!(!shown.contains("fake-token"), "{shown}");
    assert!(!shown.contains('\u{2028}'), "{shown}");
}

/// Difference from Python: a `result` that is not a list of updates is a failure. Python
/// raises part way through reading it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn updates_that_are_not_a_list_fail() {
    let (channel, mut answers) = connected_case(json!({}), None);
    answers.push((200, json!({"ok": true, "result": {"update_id": 1}})));
    answers.push((200, json!({"ok": true, "result": [1]})));
    let (root, _heard) = serve(answers, Duration::ZERO);
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(Writer::default()));
    adapter
        .connect(&channel, &Secrets(Map::new()))
        .await
        .expect("connect");
    for _ in 0..2 {
        let failed = adapter.inbound(InboundDelivery::Poll).await;
        assert!(
            matches!(failed, Err(AdapterError::Platform(_))),
            "{failed:?}"
        );
    }
}

/// A poll that moves the offset stores it, and a refused store fails the poll as Python's
/// raising callback does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_offset_store_fails_the_poll() {
    let (channel, mut answers) = connected_case(json!({}), None);
    answers.push((
        200,
        json!({"ok": true, "result": [{"update_id": 1, "poll": {}}]}),
    ));
    let (root, _heard) = serve(answers, Duration::ZERO);
    let writer = Writer {
        writes: Mutex::default(),
        refusal: Some(AdapterError::Transient("store unavailable".to_owned())),
    };
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(writer));
    adapter
        .connect(&channel, &Secrets(Map::new()))
        .await
        .expect("connect");
    let failed = adapter.inbound(InboundDelivery::Poll).await;
    assert_eq!(
        failed,
        Err(AdapterError::Transient("store unavailable".to_owned()))
    );
}

/// A long poll is given its own time limit in place of the thirty seconds of an ordinary
/// call; a slower answer than that limit is a timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_can_have_its_own_time_limit() {
    let (root, _heard) = serve(
        vec![(200, json!({"ok": true, "result": []}))],
        Duration::from_millis(1500),
    );
    let http = TelegramHttp::new(&root, TOKEN, None).expect("client");
    let started = Instant::now();
    let got = http
        .call_within("getUpdates", None, Duration::from_millis(300))
        .await;
    assert_eq!(got, Err(TelegramHttpError::TimedOut));
    assert!(
        started.elapsed() < Duration::from_millis(1400),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_is_shown_in_the_chat_or_its_topic() {
    let (channel, mut answers) = connected_case(json!({}), None);
    let done = (200, json!({"ok": true, "result": true}));
    let refused = (200, json!({"ok": false, "description": "no"}));
    answers.extend([done.clone(), done, refused]);
    let (root, heard) = serve(answers, Duration::ZERO);
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(Writer::default()));
    adapter
        .connect(&channel, &Secrets(Map::new()))
        .await
        .expect("connect");
    let before = heard.lock().expect("heard").len();
    assert_eq!(adapter.send_typing("123", None).await, Ok(()));
    assert_eq!(adapter.send_typing("-42", Some("7")).await, Ok(()));
    let refused = adapter.send_typing("123", None).await;
    assert!(
        matches!(refused, Err(AdapterError::Platform(_))),
        "{refused:?}"
    );
    let typing = json!(["sendChatAction", {"chat_id": "123", "action": "typing"}]);
    let in_topic = json!([
        "sendChatAction",
        {"chat_id": "-42", "action": "typing", "message_thread_id": 7},
    ]);
    let heard = heard.lock().expect("heard")[before..].to_vec();
    assert_eq!(heard, [typing.clone(), in_topic, typing]);
}

/// Python's `send_typing` goes through its retrying request, like every other call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_typing_call_is_repeated_after_a_passing_failure() {
    let (channel, mut answers) = connected_case(json!({}), None);
    answers.extend([
        (500, json!({"ok": false, "description": "down"})),
        (200, json!({"ok": true, "result": true})),
    ]);
    let (root, heard) = serve(answers, Duration::ZERO);
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(Writer::default()));
    adapter
        .connect(&channel, &Secrets(Map::new()))
        .await
        .expect("connect");
    let before = heard.lock().expect("heard").len();
    assert_eq!(adapter.send_typing("123", None).await, Ok(()));
    let typing = json!(["sendChatAction", {"chat_id": "123", "action": "typing"}]);
    let heard = heard.lock().expect("heard")[before..].to_vec();
    assert_eq!(heard, [typing.clone(), typing]);
}

/// Every keyboard button shown gets a fresh callback token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_buttons_carry_callback_tokens() {
    let (channel, mut answers) = connected_case(json!({}), None);
    answers.push((200, json!({"ok": true, "result": {"message_id": 5}})));
    let (root, heard) = serve(answers, Duration::ZERO);
    let adapter = TelegramAdapter::with_api_root(&root, Arc::new(Writer::default()));
    adapter
        .connect(&channel, &Secrets(Map::new()))
        .await
        .expect("connect");
    let message = outbound(&json!({
        "destination": "123",
        "content": "pick",
        "session_id": "s1",
        "metadata": {"inline_keyboard": [[
            {"text": "A", "value": "a"},
            {"text": "B", "value": "b"},
        ]]},
    }));
    assert_eq!(adapter.outbound(&message).await, Ok(Some("5".to_owned())));
    let heard = heard.lock().expect("heard").clone();
    let row = &heard[3][1]["reply_markup"]["inline_keyboard"][0];
    assert_ne!(row[0]["callback_data"], row[1]["callback_data"]);
    let row = callbacks_hidden(row.clone());
    assert_eq!(row[0]["callback_data"], "<callback>");
    assert_eq!(row[1]["callback_data"], "<callback>");
    assert_eq!(heard.len(), 4);
}
