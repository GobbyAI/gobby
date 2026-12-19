//! The Telegram adapter's in-place edit of a stored message against a loopback Bot API.
//!
//! Ported from the edit cases of Python's `tests/communications/adapters/test_telegram.py`
//! and the adapter half of `tests/communications/test_telegram_decisions.py`; each ported
//! test names its Python test. A test-only [`DecisionPublisher`] hands
//! `edit_keyboard_message` the real adapter, so the decision cases run end to end on fakes.
//! Nothing here reaches Telegram; the fake listens on 127.0.0.1 only.
//!
//! Callback tokens are checked the way Telegram delivers them: a `callback_query` update
//! read through a poll, whose `callback_status` says whether the registry resolved it.

use std::collections::VecDeque;
use std::future::ready;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use chrono::Utc;
use gobby_comms::adapter::{
    AdapterError, ChannelAdapter, InboundDelivery, OutboundMessage, SecretLookup,
};
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::store::StoreError;
use gobby_comms::telegram_adapter::{ChannelConfigWriter, TelegramAdapter};
use gobby_comms::telegram_decisions::{
    AnswerLedger, ChunkRecorder, DecisionContext, DecisionError, DecisionLocks, DecisionPublisher,
    DecisionStore, EditError, Responder, StoredEdit, edit_keyboard_message, generation,
};
use gobby_comms::telegram_formatting::{TELEGRAM_MAX_MESSAGE_LENGTH, labeled_chunks};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const TOKEN: &str = "123:fake-token";
const CHAT: &str = "2222222";
const LABEL: &str = "Lane 4";
const SOURCE_ID: Uuid = Uuid::from_u128(0x5ead_0000_0000_4000_8000_0000_0000_0005);
const SESSION_ID: Uuid = Uuid::from_u128(0x5e55_0000_0000_4000_8000_0000_0000_0007);
/// The fixed text of a chunk record the store refused; never the store's own error.
const RECORD_FAILED: &str = "could not record the Telegram message chunks";
/// What a recovery button carries (Python's `_RECOVERY_CALLBACK_DATA`).
const RECOVERY_DATA: &str = "gobby:recover";
/// The Display texts of the transport failures an edit can meet on the loopback fake.
const TRANSPORT_FAILURES: [&str; 2] = [
    "the Telegram request failed before a complete answer",
    "the connection to Telegram was reset before it answered",
];

static NEXT_UPDATE: AtomicI64 = AtomicI64::new(1);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------
// The fake Bot API
// ---------------------------------------------------------------------------------------

/// Everything an edit did, in order: each Bot API call as `(method, body)` and each chunk
/// record or decision-row write as a pseudo-call (`record`, `stage`, `restore`). Connecting
/// and polling are left out.
type Log = Arc<Mutex<Vec<(String, Value)>>>;

/// How the fake answers one call.
enum Reply {
    Answer(u16, Value),
    /// Reads the request, then closes the connection without an answer.
    HangUp,
}

struct Api {
    root: String,
    log: Log,
    /// Updates the next polls deliver, one per poll.
    updates: Arc<Mutex<VecDeque<Value>>>,
}

/// Answers connect and poll calls itself and every other call through `script`, for as long
/// as the test runs.
fn serve(mut script: impl FnMut(&str, &Value) -> Reply + Send + 'static) -> Api {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let root = format!("http://{}", listener.local_addr().expect("address"));
    let log = Log::default();
    let updates: Arc<Mutex<VecDeque<Value>>> = Arc::default();
    let (heard, queued) = (Arc::clone(&log), Arc::clone(&updates));
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                return;
            };
            let (path, body) = read_request(&mut stream);
            let method = path
                .strip_prefix(&format!("/bot{TOKEN}/"))
                .map_or_else(|| "<unexpected path>".to_owned(), str::to_owned);
            let reply = match method.as_str() {
                "getMe" => Reply::Answer(
                    200,
                    json!({"ok": true, "result": {"id": 99, "username": "gobbybot"}}),
                ),
                "setMyCommands" | "deleteWebhook" => Reply::Answer(200, ok()),
                "getUpdates" => {
                    let update: Vec<Value> = lock(&queued).pop_front().into_iter().collect();
                    Reply::Answer(200, json!({"ok": true, "result": update}))
                }
                _ => {
                    lock(&heard).push((method.clone(), body.clone()));
                    script(&method, &body)
                }
            };
            if let Reply::Answer(status, answer) = reply {
                let text = answer.to_string();
                let reply = format!(
                    "HTTP/1.1 {status} Answer\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{text}",
                    text.len()
                );
                drop(stream.write_all(reply.as_bytes()));
            }
        }
    });
    Api { root, log, updates }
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

fn ok() -> Value {
    json!({"ok": true, "result": true})
}

fn sent(message_id: i64) -> Reply {
    Reply::Answer(
        200,
        json!({"ok": true, "result": {"message_id": message_id}}),
    )
}

/// A refusal as Telegram gives it: HTTP 400 with the reason in the body.
fn refused(description: &str) -> Reply {
    Reply::Answer(
        400,
        json!({"ok": false, "error_code": 400, "description": description}),
    )
}

/// A 2xx answer with `ok: false`.
fn declined(description: &str) -> Reply {
    Reply::Answer(200, json!({"ok": false, "description": description}))
}

/// Accepts every call; `sendMessage` answers ids counting up from `first_id`.
fn telegram(first_id: i64) -> impl FnMut(&str, &Value) -> Reply + Send + 'static {
    let mut next_id = first_id;
    move |method, _| {
        if method == "sendMessage" {
            next_id += 1;
            sent(next_id - 1)
        } else {
            Reply::Answer(200, ok())
        }
    }
}

fn calls(api: &Api) -> Vec<(String, Value)> {
    lock(&api.log).clone()
}

fn forget(api: &Api) {
    lock(&api.log).clear();
}

/// A JSON id as Python's `str` writes it.
fn id_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The log as `method message_id` lines; `sendMessage` stands alone, a record lists its ids.
fn steps(api: &Api) -> Vec<String> {
    lock(&api.log)
        .iter()
        .map(|(method, body)| match method.as_str() {
            "sendMessage" => method.clone(),
            "record" => format!(
                "record {}",
                body.as_array()
                    .map(|ids| ids.iter().map(id_text).collect::<Vec<_>>().join(","))
                    .unwrap_or_default()
            ),
            "stage" | "restore" => format!("{method} {body}"),
            _ => format!("{method} {}", id_text(&body["message_id"])),
        })
        .collect()
}

fn buttons(body: &Value) -> Vec<&Value> {
    body["reply_markup"]["inline_keyboard"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .collect()
}

fn button_data(body: &Value) -> Vec<String> {
    buttons(body)
        .iter()
        .map(|button| {
            button["callback_data"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

fn button_texts(body: &Value) -> Vec<String> {
    buttons(body)
        .iter()
        .map(|button| button["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

// ---------------------------------------------------------------------------------------
// The adapter, its stored message and its recorder
// ---------------------------------------------------------------------------------------

struct NoSecrets;

impl SecretLookup for NoSecrets {
    fn resolve(&self, _name: &str) -> Option<String> {
        None
    }
}

/// Accepts every stored setting (the poll offset).
struct Discard;

impl ChannelConfigWriter for Discard {
    fn update<'a>(
        &'a self,
        _channel_id: Uuid,
        _values: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        Box::pin(ready(Ok(())))
    }
}

fn channel(config: &Value) -> ChannelConfig {
    let mut config_json = Map::new();
    config_json.insert("bot_token".to_owned(), json!(TOKEN));
    config_json.extend(config.as_object().cloned().unwrap_or_default());
    ChannelConfig {
        id: Uuid::nil(),
        channel_type: "telegram".to_owned(),
        name: "tg".to_owned(),
        enabled: true,
        config_json,
        webhook_secret: None,
    }
}

async fn connected_with(api: &Api, config: &Value) -> TelegramAdapter {
    let adapter = TelegramAdapter::with_api_root(&api.root, Arc::new(Discard));
    adapter
        .connect(&channel(config), &NoSecrets)
        .await
        .expect("connect");
    adapter
}

async fn connected(api: &Api) -> TelegramAdapter {
    connected_with(api, &json!({})).await
}

fn stored(root: Option<&str>, metadata: Value) -> CommsMessage {
    CommsMessage {
        id: SOURCE_ID,
        channel_id: Uuid::nil(),
        direction: Direction::Outbound,
        content: String::new(),
        created_at: Utc::now(),
        identity_id: None,
        content_type: "text".to_owned(),
        platform_message_id: root.map(str::to_owned),
        platform_thread_id: None,
        session_id: Some(SESSION_ID),
        status: "sent".to_owned(),
        error: None,
        metadata_json: metadata,
    }
}

fn outbound(content: &str, metadata: &Value) -> OutboundMessage {
    OutboundMessage {
        platform_destination: CHAT.to_owned(),
        content: content.to_owned(),
        content_type: "text".to_owned(),
        platform_thread_id: None,
        id: Some(SOURCE_ID.to_string()),
        session_id: Some(SESSION_ID.to_string()),
        metadata: metadata.as_object().cloned().unwrap_or_default(),
    }
}

/// Writes each record into the log, and refuses it with a store error when `fail` is set.
struct Recorder {
    log: Log,
    fail: bool,
}

impl ChunkRecorder for Recorder {
    fn record(&self, chunk_ids: Vec<String>) -> BoxFut<'_, Result<(), StoreError>> {
        lock(&self.log).push(("record".to_owned(), json!(chunk_ids)));
        Box::pin(ready(if self.fail {
            Err(StoreError::Direction)
        } else {
            Ok(())
        }))
    }
}

fn recorder(api: &Api) -> Recorder {
    Recorder {
        log: Arc::clone(&api.log),
        fail: false,
    }
}

/// An edit in `CHAT` under `LABEL` at generation 1, the shape every decision edit has.
async fn edit(
    adapter: &TelegramAdapter,
    source: &CommsMessage,
    content: &str,
    keyboard: Option<&Value>,
    recorder: &Recorder,
) -> Result<(), EditError> {
    adapter
        .edit_stored_message(StoredEdit {
            source,
            content,
            chat_id: CHAT,
            sender_label: Some(LABEL),
            inline_keyboard: keyboard,
            callback_generation: 1,
            record_chunk_ids: recorder,
        })
        .await
}

fn keyboard(buttons: &[(&str, &str)]) -> Value {
    json!([buttons
        .iter()
        .map(|(text, value)| json!({"text": text, "value": value}))
        .collect::<Vec<_>>()])
}

/// The most buttons a keyboard may have: 4 rows of 8.
fn widest_keyboard() -> Value {
    Value::Array(
        (0..4)
            .map(|row| {
                Value::Array(
                    (0..8)
                        .map(|column| json!({"text": format!("B{row}{column}"), "value": format!("v{row}{column}")}))
                        .collect(),
                )
            })
            .collect(),
    )
}

/// A decision text `words` words long.
fn question(words: usize) -> String {
    format!("Ship it?\n{}", "word ".repeat(words))
}

fn chunks(content: &str) -> Vec<String> {
    labeled_chunks(content, TELEGRAM_MAX_MESSAGE_LENGTH, Some(LABEL)).expect("chunks")
}

/// A click on `data` shown on `message_id` in `chat`, delivered by a poll; answers the
/// click's metadata.
async fn click_in(
    adapter: &TelegramAdapter,
    api: &Api,
    chat: &str,
    data: &str,
    message_id: &str,
) -> Map<String, Value> {
    let update_id = NEXT_UPDATE.fetch_add(1, Ordering::Relaxed);
    let message_id: i64 = message_id.parse().expect("numeric message id");
    lock(&api.updates).push_back(json!({
        "update_id": update_id,
        "callback_query": {
            "id": format!("q{update_id}"),
            "from": {"id": 1_111_111, "username": "tester"},
            "message": {"message_id": message_id, "chat": {"id": chat, "type": "private"}},
            "data": data,
        },
    }));
    let mut messages = adapter.inbound(InboundDelivery::Poll).await.expect("poll");
    assert_eq!(messages.len(), 1, "one click per poll");
    messages.remove(0).metadata
}

async fn click(
    adapter: &TelegramAdapter,
    api: &Api,
    data: &str,
    message_id: &str,
) -> Map<String, Value> {
    click_in(adapter, api, CHAT, data, message_id).await
}

fn is_transport(error: &EditError) -> bool {
    matches!(error, EditError::Other(text) if TRANSPORT_FAILURES.contains(&text.as_str()))
}

// ---------------------------------------------------------------------------------------
// Python's adapter edit cases
// ---------------------------------------------------------------------------------------

// py: test_edit_message_calls_edit_message_text_with_html (test_telegram.py:696)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_rewrites_one_chunk_as_html() {
    let api = serve(telegram(12_345));
    let adapter = connected(&api).await;
    let source = stored(Some("12345"), json!({}));
    let recorder = recorder(&api);

    let edited = adapter
        .edit_stored_message(StoredEdit {
            source: &source,
            content: "**updated**",
            chat_id: "chat999",
            sender_label: None,
            inline_keyboard: None,
            callback_generation: 0,
            record_chunk_ids: &recorder,
        })
        .await;

    assert_eq!(edited, Ok(()));
    assert_eq!(
        calls(&api),
        vec![(
            "editMessageText".to_owned(),
            json!({
                "chat_id": "chat999",
                "message_id": "12345",
                "text": "<b>updated</b>",
                "parse_mode": "HTML",
            }),
        )]
    );
}

// py: test_edit_agent_menu_replaces_keyboard_with_live_callbacks (test_telegram.py:724)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edited_keyboard_carries_live_callbacks() {
    let api = serve(telegram(12_345));
    let adapter = connected(&api).await;
    let mut source = stored(
        Some("12345"),
        json!({"platform_destination": "chat999", "callback_action": "agent_target"}),
    );
    source.session_id = None;
    let menu = keyboard(&[("\u{2713} Pick B", "select-b")]);
    let recorder = recorder(&api);

    let edited = adapter
        .edit_stored_message(StoredEdit {
            source: &source,
            content: "Active: B\nChoose one:",
            chat_id: "chat999",
            sender_label: None,
            inline_keyboard: Some(&menu),
            callback_generation: 0,
            record_chunk_ids: &recorder,
        })
        .await;

    assert_eq!(edited, Ok(()));
    assert_eq!(steps(&api), vec!["editMessageText 12345"]);
    let body = calls(&api).remove(0).1;
    assert_eq!(button_texts(&body), vec!["\u{2713} Pick B"]);
    let token = button_data(&body).remove(0);
    let clicked = click_in(&adapter, &api, "chat999", &token, "12345").await;
    assert_eq!(clicked["callback_status"], "ok");
    assert_eq!(clicked["callback_value"], "select-b");
    assert_eq!(clicked["callback_action"], "agent_target");
    assert_eq!(clicked["callback_source_id"], json!(SOURCE_ID.to_string()));
}

// py: test_edit_agent_menu_invalidates_previous_keyboard_tokens (test_telegram.py:767)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edited_keyboard_invalidates_the_previous_tokens() {
    let api = serve(telegram(12_345));
    let adapter = connected(&api).await;
    let metadata = json!({
        "platform_destination": CHAT,
        "callback_action": "agent_target",
        "inline_keyboard": keyboard(&[("Pick A", "select-a")]),
    });
    let mut message = outbound("Choose one:", &metadata);
    message.session_id = None;
    assert_eq!(
        adapter.outbound(&message).await,
        Ok(Some("12345".to_owned()))
    );
    let old_token = button_data(&calls(&api)[0].1).remove(0);
    forget(&api);
    let mut source = stored(Some("12345"), metadata);
    source.session_id = None;
    let menu = keyboard(&[("\u{2713} Pick B", "select-b")]);
    let recorder = recorder(&api);

    let edited = adapter
        .edit_stored_message(StoredEdit {
            source: &source,
            content: "Choose one:",
            chat_id: CHAT,
            sender_label: None,
            inline_keyboard: Some(&menu),
            callback_generation: 0,
            record_chunk_ids: &recorder,
        })
        .await;

    assert_eq!(edited, Ok(()));
    assert_eq!(steps(&api), vec!["editMessageText 12345"]);
    let new_token = button_data(&calls(&api)[0].1).remove(0);
    let old = click(&adapter, &api, &old_token, "12345").await;
    let new = click(&adapter, &api, &new_token, "12345").await;
    assert_eq!(old["callback_status"], "invalid");
    assert_eq!(new["callback_status"], "ok");
    assert_eq!(new["callback_value"], "select-b");
}

// py: test_edit_message_labels_after_rendering_fenced_markdown (test_telegram.py:816)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_labels_after_rendering_fenced_markdown() {
    let api = serve(telegram(12_345));
    let adapter = connected(&api).await;
    let source = stored(Some("12345"), json!({}));
    let recorder = recorder(&api);

    let edited = adapter
        .edit_stored_message(StoredEdit {
            source: &source,
            content: "```python\nprint(1)\n```",
            chat_id: "chat999",
            sender_label: Some("Lane <4>"),
            inline_keyboard: None,
            callback_generation: 0,
            record_chunk_ids: &recorder,
        })
        .await;

    assert_eq!(edited, Ok(()));
    assert_eq!(steps(&api), vec!["editMessageText 12345"]);
    let text = calls(&api)[0].1["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        text.starts_with("<b>Lane &lt;4&gt;:</b>\n<pre><code"),
        "{text}"
    );
    assert!(text.contains("print(1)"), "{text}");
}

// py: test_edit_message_treats_not_modified_as_success (test_telegram.py:839)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unchanged_edit_without_buttons_succeeds() {
    let api = serve(|_, _| {
        refused(
            "Bad Request: message is not modified: specified new message content and reply \
             markup are exactly the same as a current content and reply markup of the message",
        )
    });
    let adapter = connected(&api).await;
    let source = stored(Some("12345"), json!({}));
    let recorder = recorder(&api);

    let edited = adapter
        .edit_stored_message(StoredEdit {
            source: &source,
            content: "unchanged",
            chat_id: "chat999",
            sender_label: None,
            inline_keyboard: None,
            callback_generation: 0,
            record_chunk_ids: &recorder,
        })
        .await;

    assert_eq!(edited, Ok(()));
    assert_eq!(steps(&api), vec!["editMessageText 12345"]);
    assert_eq!(calls(&api)[0].1["text"], "unchanged");
}

// py: test_edit_message_rejection_keeps_reason_and_redacts_token (test_telegram.py:866)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_edit_keeps_the_reason_without_the_token() {
    let api = serve(|_, _| refused("Bad Request: can't parse entities: unsupported start tag"));
    let adapter = connected(&api).await;
    let source = stored(Some("12345"), json!({}));
    let recorder = recorder(&api);

    let edited = adapter
        .edit_stored_message(StoredEdit {
            source: &source,
            content: "changed",
            chat_id: "chat999",
            sender_label: None,
            inline_keyboard: None,
            callback_generation: 0,
            record_chunk_ids: &recorder,
        })
        .await;

    assert_eq!(
        edited,
        Err(EditError::NotApplied(
            "Telegram editMessageText failed with HTTP 400: Bad Request: can't parse entities: \
             unsupported start tag"
                .to_owned()
        ))
    );
    let shown = edited
        .err()
        .map(|error| error.to_string())
        .unwrap_or_default();
    assert!(!shown.contains(TOKEN), "{shown}");
    assert!(!shown.contains("/bot"), "{shown}");
    assert!(!shown.contains(&api.root), "{shown}");
}

// ---------------------------------------------------------------------------------------
// Error classification
// ---------------------------------------------------------------------------------------

/// "Message is not modified" is success only for a chunk edited without buttons.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unchanged_edit_with_buttons_is_refused() {
    let api = serve(|_, _| refused("Bad Request: message is not modified"));
    let adapter = connected(&api).await;
    let source = stored(Some("99"), json!({}));
    let ship = keyboard(&[("Ship", "ship")]);

    let edited = edit(&adapter, &source, "Ship it?", Some(&ship), &recorder(&api)).await;

    assert_eq!(
        edited,
        Err(EditError::NotApplied(
            "Telegram editMessageText failed with HTTP 400: Bad Request: message is not modified"
                .to_owned()
        ))
    );
    assert_eq!(steps(&api), vec!["editMessageText 99"]);
}

/// The match is case-insensitive, and an unmodified chunk counts as changed: a later
/// refusal is no longer `NotApplied`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unmodified_chunk_counts_as_changed() {
    let api = serve(|_, body| {
        if body["message_id"] == "200" {
            refused("Bad Request: MESSAGE IS NOT MODIFIED")
        } else {
            refused("Bad Request: message can't be edited")
        }
    });
    let adapter = connected(&api).await;
    let content = question(1000);
    assert_eq!(chunks(&content).len(), 2);
    let source = stored(Some("200"), json!({"platform_message_ids": ["200", "201"]}));
    let ship = keyboard(&[("Ship", "ship")]);

    let edited = edit(&adapter, &source, &content, Some(&ship), &recorder(&api)).await;

    assert_eq!(
        edited,
        Err(EditError::Other(
            "Telegram editMessageText failed with HTTP 400: Bad Request: message can't be edited"
                .to_owned()
        ))
    );
    assert_eq!(
        steps(&api),
        vec!["editMessageText 200", "editMessageText 201"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unmodified_chunk_without_buttons_lets_the_edit_go_on() {
    let api = serve(|_, body| {
        if body["message_id"] == "200" {
            refused("Bad Request: Message Is Not Modified")
        } else {
            Reply::Answer(200, ok())
        }
    });
    let adapter = connected(&api).await;
    let content = question(1000);
    let source = stored(Some("200"), json!({"platform_message_ids": ["200", "201"]}));
    let ship = keyboard(&[("Ship", "ship")]);

    let edited = edit(&adapter, &source, &content, Some(&ship), &recorder(&api)).await;

    assert_eq!(edited, Ok(()));
    assert_eq!(
        steps(&api),
        vec!["editMessageText 200", "editMessageText 201"]
    );
}

/// A refusal after an existing chunk changed is not `NotApplied`: Telegram shows part of
/// the edit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_after_a_chunk_changed_is_not_reversible() {
    let api = serve(|_, body| {
        if body["message_id"] == "201" {
            refused("Bad Request: message can't be edited")
        } else {
            Reply::Answer(200, ok())
        }
    });
    let adapter = connected(&api).await;
    let content = question(1000);
    let source = stored(Some("200"), json!({"platform_message_ids": ["200", "201"]}));

    let edited = edit(&adapter, &source, &content, None, &recorder(&api)).await;

    assert_eq!(
        edited,
        Err(EditError::Other(
            "Telegram editMessageText failed with HTTP 400: Bad Request: message can't be edited"
                .to_owned()
        ))
    );
    assert_eq!(
        steps(&api),
        vec!["editMessageText 200", "editMessageText 201"]
    );
}

/// Telegram may have applied a call it never answered, so a transport failure is never
/// `NotApplied`, even before any chunk changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transport_failure_is_never_not_applied() {
    let api = serve(|_, _| Reply::HangUp);
    let adapter = connected(&api).await;
    let source = stored(Some("99"), json!({}));

    let edited = edit(&adapter, &source, "Ship it?", None, &recorder(&api)).await;

    assert!(
        edited.as_ref().err().is_some_and(is_transport),
        "{edited:?}"
    );
    assert_eq!(steps(&api), vec!["editMessageText 99"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transport_failure_after_a_chunk_changed_is_passed_through() {
    let api = serve(|_, body| {
        if body["message_id"] == "201" {
            Reply::HangUp
        } else {
            Reply::Answer(200, ok())
        }
    });
    let adapter = connected(&api).await;
    let content = question(1000);
    let source = stored(Some("200"), json!({"platform_message_ids": ["200", "201"]}));

    let edited = edit(&adapter, &source, &content, None, &recorder(&api)).await;

    assert!(
        edited.as_ref().err().is_some_and(is_transport),
        "{edited:?}"
    );
    assert_eq!(
        steps(&api),
        vec!["editMessageText 200", "editMessageText 201"]
    );
}

/// Difference from Python: a 2xx answer that cannot be read may still have applied the
/// edit, so it is not `NotApplied`. Python's `response.json()` error reads as not applied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_answer_to_an_edit_is_not_reversible() {
    let api = serve(|_, _| Reply::Answer(200, json!("done")));
    let adapter = connected(&api).await;
    let source = stored(Some("99"), json!({}));

    let edited = edit(&adapter, &source, "Ship it?", None, &recorder(&api)).await;

    assert_eq!(
        edited,
        Err(EditError::Other(
            "Telegram editMessageText returned a non-object response".to_owned()
        ))
    );
    assert_eq!(steps(&api), vec!["editMessageText 99"]);
}

/// No error text names the Bot API URL or the bot token, whether Telegram's reason came
/// with a refusal status or with `ok: false`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_error_names_the_bot_token() {
    let mut answered = 0;
    let api = serve(move |_, _| {
        answered += 1;
        if answered == 1 {
            refused(&format!("Bad Request: chat bot{TOKEN} gone"))
        } else {
            declined(&format!("Bad Request: bot{TOKEN} again"))
        }
    });
    let adapter = connected(&api).await;
    let source = stored(Some("99"), json!({}));

    let by_status = edit(&adapter, &source, "Ship it?", None, &recorder(&api)).await;
    let by_answer = edit(&adapter, &source, "Ship it?", None, &recorder(&api)).await;

    assert_eq!(
        by_status,
        Err(EditError::NotApplied(
            "Telegram editMessageText failed with HTTP 400: Bad Request: chat bot*** gone"
                .to_owned()
        ))
    );
    assert_eq!(
        by_answer,
        Err(EditError::NotApplied(
            "Telegram editMessageText failed: Bad Request: bot*** again".to_owned()
        ))
    );
    for error in [by_status, by_answer] {
        let shown = error
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        assert!(!shown.contains("fake-token"), "{shown}");
        assert!(!shown.contains("/bot"), "{shown}");
        assert!(!shown.contains(&api.root), "{shown}");
    }
}

/// Python raises `RuntimeError("Adapter not initialized")` inside the edit, so nothing
/// changed and the edit was not applied.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_before_connect_changes_nothing() {
    let api = serve(telegram(1));
    let adapter = TelegramAdapter::with_api_root(&api.root, Arc::new(Discard));
    let source = stored(Some("99"), json!({}));

    let edited = edit(&adapter, &source, "Ship it?", None, &recorder(&api)).await;

    assert_eq!(
        edited,
        Err(EditError::NotApplied(
            "Telegram adapter is not connected".to_owned()
        ))
    );
    assert!(calls(&api).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_message_without_its_root_id_is_refused() {
    let api = serve(telegram(1));
    let adapter = connected(&api).await;
    for root in [None, Some("")] {
        let source = stored(root, json!({"platform_message_ids": ["200"]}));

        let edited = edit(&adapter, &source, "Ship it?", None, &recorder(&api)).await;

        assert_eq!(
            edited,
            Err(EditError::Other(
                "Cannot edit a stored Telegram message without its platform ID".to_owned()
            ))
        );
    }
    assert!(calls(&api).is_empty());
}

// ---------------------------------------------------------------------------------------
// Chunks: seeding, growth, shrinking
// ---------------------------------------------------------------------------------------

/// The stored chunk ids seed an edit after a restart, integer ids included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_chunk_ids_seed_an_edit_after_restart() {
    let api = serve(telegram(1));
    let adapter = connected(&api).await;
    let source = stored(Some("200"), json!({"platform_message_ids": [200, 201]}));
    let yes = keyboard(&[("Yes", "yes")]);

    let edited = edit(&adapter, &source, "Short now?", Some(&yes), &recorder(&api)).await;

    assert_eq!(edited, Ok(()));
    assert_eq!(
        steps(&api),
        vec!["editMessageText 200", "deleteMessage 201", "record 200"]
    );
    let token = button_data(&calls(&api)[0].1).remove(0);
    assert_eq!(
        click(&adapter, &api, &token, "200").await["callback_status"],
        "ok"
    );
}

/// Stored ids whose first is not the stored root belong to another message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_chunks_of_another_root_are_not_seeded() {
    let api = serve(telegram(1));
    let adapter = connected(&api).await;
    let source = stored(Some("200"), json!({"platform_message_ids": ["999", "201"]}));

    let edited = edit(&adapter, &source, "Short now?", None, &recorder(&api)).await;

    assert_eq!(edited, Ok(()));
    assert_eq!(steps(&api), vec!["editMessageText 200"]);
}

/// Over existing chunks the new keyboard goes on the final chunk only, with its text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewritten_message_carries_its_buttons_on_the_last_chunk() {
    let api = serve(telegram(1));
    let adapter = connected(&api).await;
    let content = question(1000);
    let texts = chunks(&content);
    assert_eq!(texts.len(), 2);
    let source = stored(Some("200"), json!({"platform_message_ids": ["200", "201"]}));
    let ship = keyboard(&[("Ship", "ship")]);

    let edited = edit(&adapter, &source, &content, Some(&ship), &recorder(&api)).await;

    assert_eq!(edited, Ok(()));
    assert_eq!(
        steps(&api),
        vec!["editMessageText 200", "editMessageText 201"]
    );
    let heard = calls(&api);
    assert_eq!(heard[0].1["text"], json!(texts[0]));
    assert!(heard[0].1.get("reply_markup").is_none());
    assert_eq!(heard[1].1["text"], json!(texts[1]));
    let token = button_data(&heard[1].1).remove(0);
    assert!(token.starts_with("gobby:1."), "{token}");
    assert_eq!(
        click(&adapter, &api, &token, "200").await["callback_status"],
        "invalid"
    );
    assert_eq!(
        click(&adapter, &api, &token, "201").await["callback_status"],
        "ok"
    );
}

/// Added chunks go out without buttons and are recorded before any existing chunk changes;
/// the old last chunk shows recovery buttons until the new keyboard is out, then loses them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_added_chunk_goes_out_bare_and_is_recorded_first() {
    let api = serve(telegram(300));
    let adapter = connected(&api).await;
    let content = question(2000);
    let texts = chunks(&content);
    assert_eq!(texts.len(), 3);
    let source = stored(
        Some("99"),
        json!({"inline_keyboard": keyboard(&[("Approve", "approve"), ("Changes", "changes")])}),
    );
    let ship = keyboard(&[("Ship", "ship")]);

    let edited = edit(&adapter, &source, &content, Some(&ship), &recorder(&api)).await;

    assert_eq!(edited, Ok(()));
    assert_eq!(
        steps(&api),
        vec![
            "sendMessage",
            "sendMessage",
            "record 99,300,301",
            "editMessageText 99",
            "editMessageReplyMarkup 301",
            "editMessageReplyMarkup 99",
        ]
    );
    let heard = calls(&api);
    for (index, text) in [(0, &texts[1]), (1, &texts[2])] {
        assert_eq!(
            heard[index].1,
            json!({"chat_id": CHAT, "text": text, "parse_mode": "HTML"})
        );
    }
    assert_eq!(heard[3].1["text"], json!(texts[0]));
    assert_eq!(button_texts(&heard[3].1), vec!["Approve", "Changes"]);
    assert_eq!(button_data(&heard[3].1), vec![RECOVERY_DATA, RECOVERY_DATA]);
    let token = button_data(&heard[4].1).remove(0);
    assert!(token.starts_with("gobby:1."), "{token}");
    assert_eq!(heard[5].1, json!({"chat_id": CHAT, "message_id": "99"}));
    // A recovery button carries no token, so it never answers.
    assert_eq!(
        click(&adapter, &api, RECOVERY_DATA, "99").await["callback_status"],
        "invalid"
    );
    assert_eq!(
        click(&adapter, &api, &token, "301").await["callback_status"],
        "ok"
    );
}

/// Clearing the recovery buttons is best effort: the edit is already published.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_recovery_clear_keeps_the_published_edit() {
    let mut next_id = 300;
    let api = serve(move |method, body| match method {
        "sendMessage" => {
            next_id += 1;
            sent(next_id - 1)
        }
        "editMessageReplyMarkup" if body.get("reply_markup").is_none() => {
            refused("Bad Request: message can't be edited")
        }
        _ => Reply::Answer(200, ok()),
    });
    let adapter = connected(&api).await;
    let source = stored(
        Some("99"),
        json!({"inline_keyboard": keyboard(&[("Approve", "approve")])}),
    );
    let ship = keyboard(&[("Ship", "ship")]);

    let edited = edit(
        &adapter,
        &source,
        &question(1000),
        Some(&ship),
        &recorder(&api),
    )
    .await;

    assert_eq!(edited, Ok(()));
    assert_eq!(
        steps(&api),
        vec![
            "sendMessage",
            "record 99,300",
            "editMessageText 99",
            "editMessageReplyMarkup 300",
            "editMessageReplyMarkup 99",
        ]
    );
    let token = button_data(&calls(&api)[3].1).remove(0);
    assert_eq!(
        click(&adapter, &api, &token, "300").await["callback_status"],
        "ok"
    );
}

/// A surplus chunk Telegram will not delete stays tracked, so the next edit tries again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undeletable_chunk_stays_tracked() {
    let api = serve(|method, _| {
        if method == "deleteMessage" {
            declined("Bad Request: message can't be deleted")
        } else {
            Reply::Answer(200, ok())
        }
    });
    let adapter = connected(&api).await;
    let seeded = stored(Some("200"), json!({"platform_message_ids": ["200", "201"]}));
    let unseeded = stored(Some("200"), json!({}));

    let first = edit(&adapter, &seeded, "Short now?", None, &recorder(&api)).await;
    let second = edit(&adapter, &unseeded, "Shorter?", None, &recorder(&api)).await;

    assert_eq!((first, second), (Ok(()), Ok(())));
    assert_eq!(
        steps(&api),
        vec![
            "editMessageText 200",
            "deleteMessage 201",
            "editMessageText 200",
            "deleteMessage 201",
        ]
    );
}

/// Difference from Python: Telegram answers a chunk that is already gone with HTTP 400
/// "message to delete not found", which counts as deleted. Python reads that reason only
/// from a 2xx `ok: false` answer, which Telegram does not send, and keeps tracking it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chunk_already_gone_is_no_longer_tracked() {
    let api = serve(|method, _| {
        if method == "deleteMessage" {
            refused("Bad Request: message to delete not found")
        } else {
            Reply::Answer(200, ok())
        }
    });
    let adapter = connected(&api).await;
    let seeded = stored(Some("200"), json!({"platform_message_ids": ["200", "201"]}));
    let unseeded = stored(Some("200"), json!({}));

    let first = edit(&adapter, &seeded, "Short now?", None, &recorder(&api)).await;
    let second = edit(&adapter, &unseeded, "Shorter?", None, &recorder(&api)).await;

    assert_eq!((first, second), (Ok(()), Ok(())));
    assert_eq!(
        steps(&api),
        vec![
            "editMessageText 200",
            "deleteMessage 201",
            "record 200",
            "editMessageText 200",
        ]
    );
}

/// Recording a shrunk message is best effort: the edit is already published.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_shrink_record_keeps_the_published_edit() {
    let api = serve(telegram(1));
    let adapter = connected(&api).await;
    let source = stored(Some("200"), json!({"platform_message_ids": ["200", "201"]}));
    let failing = Recorder {
        log: Arc::clone(&api.log),
        fail: true,
    };

    let edited = edit(&adapter, &source, "Short now?", None, &failing).await;

    assert_eq!(edited, Ok(()));
    assert_eq!(
        steps(&api),
        vec!["editMessageText 200", "deleteMessage 201", "record 200"]
    );
}

// ---------------------------------------------------------------------------------------
// Keyboards and remembered state
// ---------------------------------------------------------------------------------------

/// New buttons carry the stored message, its action, project and session, and the
/// generation they were issued for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_keyboard_is_issued_for_the_stored_generation() {
    let api = serve(telegram(1));
    let adapter = connected(&api).await;
    let source = stored(
        Some("99"),
        json!({
            "callback_action": "menu_action",
            "callback_project_id": "project-1",
            "callback_ttl_seconds": 30,
        }),
    );
    let menu = keyboard(&[("Open", "open")]);
    let recorder = recorder(&api);

    let edited = adapter
        .edit_stored_message(StoredEdit {
            source: &source,
            content: "Pick one",
            chat_id: CHAT,
            sender_label: Some(LABEL),
            inline_keyboard: Some(&menu),
            callback_generation: 7,
            record_chunk_ids: &recorder,
        })
        .await;

    assert_eq!(edited, Ok(()));
    assert_eq!(steps(&api), vec!["editMessageText 99"]);
    let token = button_data(&calls(&api)[0].1).remove(0);
    assert!(token.starts_with("gobby:7."), "{token}");
    let clicked = click(&adapter, &api, &token, "99").await;
    assert_eq!(clicked["callback_status"], "ok");
    assert_eq!(clicked["callback_generation"], 7);
    assert_eq!(clicked["callback_value"], "open");
    assert_eq!(clicked["callback_action"], "menu_action");
    assert_eq!(clicked["callback_project_id"], "project-1");
    assert_eq!(
        clicked["callback_session_id"],
        json!(SESSION_ID.to_string())
    );
    assert_eq!(clicked["callback_source_id"], json!(SOURCE_ID.to_string()));
}

/// The options a message was sent with are the options its edit uses: a message sent with
/// none is edited with none, though the channel has a default.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_reuses_the_link_preview_options_of_its_send() {
    let api = serve(telegram(500));
    let adapter = connected_with(
        &api,
        &json!({"link_preview_options": {"is_disabled": true}}),
    )
    .await;
    for metadata in [
        json!({"link_preview_options": null}),
        json!({}),
        json!({"link_preview_options": {"prefer_small_media": true}}),
    ] {
        adapter
            .outbound(&outbound("hi", &metadata))
            .await
            .expect("send");
    }
    forget(&api);

    for root in ["500", "501", "502"] {
        let source = stored(Some(root), json!({}));
        assert_eq!(
            edit(&adapter, &source, "edited", None, &recorder(&api)).await,
            Ok(())
        );
    }

    let heard = calls(&api);
    assert_eq!(heard.len(), 3, "{:?}", steps(&api));
    assert!(heard[0].1.get("link_preview_options").is_none());
    assert_eq!(
        heard[1].1["link_preview_options"],
        json!({"is_disabled": true})
    );
    assert_eq!(
        heard[2].1["link_preview_options"],
        json!({"is_disabled": true, "prefer_small_media": true})
    );
}

/// Overflow ids and link preview options are each kept for 1,024 messages, the least
/// recently written dropped first; an edit rewrites a message's overflow ids.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remembered_edit_state_is_bounded_least_recent_first() {
    let api = serve(telegram(10_000));
    let adapter = connected(&api).await;
    let content = question(1000);
    assert_eq!(chunks(&content).len(), 2);
    let metadata = json!({
        "telegram_sender_label": LABEL,
        "link_preview_options": {"is_disabled": true},
    });
    let mut roots = Vec::new();
    for _ in 0..1024 {
        let root = adapter
            .outbound(&outbound(&content, &metadata))
            .await
            .expect("send")
            .expect("root");
        roots.push(root);
    }
    let oldest = stored(Some(&roots[0]), json!({}));
    // Rewriting the oldest message makes its overflow ids the most recently written.
    assert_eq!(
        edit(&adapter, &oldest, &content, None, &recorder(&api)).await,
        Ok(())
    );
    adapter
        .outbound(&outbound(&content, &metadata))
        .await
        .expect("send");
    forget(&api);

    let next_oldest = stored(Some(&roots[1]), json!({}));
    let oldest_edit = edit(&adapter, &oldest, "Short now?", None, &recorder(&api)).await;
    let next_edit = edit(&adapter, &next_oldest, "Short now?", None, &recorder(&api)).await;

    assert_eq!((oldest_edit, next_edit), (Ok(()), Ok(())));
    let chunk_after = |root: &str| (root.parse::<i64>().expect("id") + 1).to_string();
    assert_eq!(
        steps(&api),
        vec![
            format!("editMessageText {}", roots[0]),
            format!("deleteMessage {}", chunk_after(&roots[0])),
            format!("record {}", roots[0]),
            format!("editMessageText {}", roots[1]),
        ]
    );
    let heard = calls(&api);
    // The oldest send's options were dropped; the next one's are kept.
    assert!(heard[0].1.get("link_preview_options").is_none());
    assert_eq!(
        heard[3].1["link_preview_options"],
        json!({"is_disabled": true})
    );
}

// ---------------------------------------------------------------------------------------
// A refused edit leaves no callback tokens behind
// ---------------------------------------------------------------------------------------

/// 64 refused edits of 32 buttons each would fill the registry's 2,048 entries and drop
/// the oldest, the live keyboard of another message, unless every refused edit discards
/// the keyboard it registered. Each edit must end in `expected`.
async fn refused_edits_leave_no_tokens(
    script: impl FnMut(&str, &Value) -> Reply + Send + 'static,
    source: &CommsMessage,
    content: &str,
    record_fails: bool,
    expected: impl Fn(&EditError) -> bool,
) {
    let api = serve(script);
    let adapter = connected(&api).await;
    let live = adapter
        .outbound(&outbound(
            "pick",
            &json!({"inline_keyboard": keyboard(&[("Keep", "keep")])}),
        ))
        .await
        .expect("send")
        .expect("root");
    let live_token = button_data(&calls(&api)[0].1).remove(0);
    let recorder = Recorder {
        log: Arc::clone(&api.log),
        fail: record_fails,
    };
    let widest = widest_keyboard();

    for _ in 0..64 {
        let edited = edit(&adapter, source, content, Some(&widest), &recorder).await;
        assert!(edited.as_ref().err().is_some_and(&expected), "{edited:?}");
    }

    let clicked = click(&adapter, &api, &live_token, &live).await;
    assert_eq!(clicked["callback_status"], "ok");
}

/// The live keyboard's send is answered 5000; every later `sendMessage` goes to `added`.
fn after_live_send(
    mut rest: impl FnMut(&str, &Value) -> Reply + Send + 'static,
) -> impl FnMut(&str, &Value) -> Reply + Send + 'static {
    let mut live_sent = false;
    move |method, body| {
        if method == "sendMessage" && !live_sent {
            live_sent = true;
            sent(5000)
        } else {
            rest(method, body)
        }
    }
}

fn one_chunk() -> CommsMessage {
    stored(Some("99"), json!({}))
}

fn growing() -> CommsMessage {
    stored(
        Some("99"),
        json!({"inline_keyboard": keyboard(&[("Old", "old")])}),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_edit_discards_its_keyboard() {
    refused_edits_leave_no_tokens(
        after_live_send(|_, _| refused("Bad Request: message can't be edited")),
        &one_chunk(),
        "Ship it?",
        false,
        |error| {
            *error
                == EditError::NotApplied(
                    "Telegram editMessageText failed with HTTP 400: Bad Request: message can't \
                     be edited"
                        .to_owned(),
                )
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_declined_edit_discards_its_keyboard() {
    refused_edits_leave_no_tokens(
        after_live_send(|_, _| declined("Bad Request: message can't be edited")),
        &one_chunk(),
        "Ship it?",
        false,
        |error| {
            *error
                == EditError::NotApplied(
                    "Telegram editMessageText failed: Bad Request: message can't be edited"
                        .to_owned(),
                )
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unmodified_buttoned_edit_discards_its_keyboard() {
    refused_edits_leave_no_tokens(
        after_live_send(|_, _| refused("Bad Request: message is not modified")),
        &one_chunk(),
        "Ship it?",
        false,
        |error| {
            *error
                == EditError::NotApplied(
                    "Telegram editMessageText failed with HTTP 400: Bad Request: message is not \
                     modified"
                        .to_owned(),
                )
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transport_failure_discards_its_keyboard() {
    refused_edits_leave_no_tokens(
        after_live_send(|_, _| Reply::HangUp),
        &one_chunk(),
        "Ship it?",
        false,
        is_transport,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_chunk_record_discards_its_keyboard() {
    refused_edits_leave_no_tokens(
        after_live_send(telegram(300)),
        &growing(),
        &question(1000),
        true,
        |error| *error == EditError::NotApplied(RECORD_FAILED.to_owned()),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_added_chunk_discards_its_keyboard() {
    refused_edits_leave_no_tokens(
        after_live_send(|_, _| declined("Bad Request: chat not found")),
        &growing(),
        &question(1000),
        false,
        |error| {
            *error
                == EditError::NotApplied("Telegram sendMessage did not return a message".to_owned())
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_attach_discards_its_keyboard() {
    refused_edits_leave_no_tokens(
        after_live_send(|method, body| match method {
            "sendMessage" => sent(300),
            "editMessageReplyMarkup" if body.get("reply_markup").is_some() => {
                declined("Bad Request: message can't be edited")
            }
            _ => Reply::Answer(200, ok()),
        }),
        &growing(),
        &question(1000),
        false,
        |error| *error == EditError::Other("Telegram editMessageReplyMarkup failed".to_owned()),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_last_chunk_discards_its_keyboard() {
    refused_edits_leave_no_tokens(
        after_live_send(|_, body| {
            if body["message_id"] == "201" {
                refused("Bad Request: message can't be edited")
            } else {
                Reply::Answer(200, ok())
            }
        }),
        &stored(Some("200"), json!({"platform_message_ids": ["200", "201"]})),
        &question(1000),
        false,
        |error| {
            *error
                == EditError::Other(
                    "Telegram editMessageText failed with HTTP 400: Bad Request: message can't \
                     be edited"
                        .to_owned(),
                )
        },
    )
    .await;
}

// ---------------------------------------------------------------------------------------
// Decision edits end to end: telegram_decisions::edit_keyboard_message over the adapter
// ---------------------------------------------------------------------------------------

/// One stored decision row, with the compare-and-set writes of Python's store. Each write
/// goes into the fake's log.
struct Row {
    row: Mutex<CommsMessage>,
    log: Log,
    record_fails: bool,
}

impl Row {
    fn stage(
        &self,
        message_id: Uuid,
        staged_from: u64,
        content: &str,
        keyboard: Option<&Value>,
    ) -> bool {
        let mut row = lock(&self.row);
        if row.id != message_id || generation(&row.metadata_json) != staged_from {
            return false;
        }
        row.content = content.to_owned();
        row.metadata_json["callback_generation"] = json!(staged_from + 1);
        match keyboard {
            Some(keyboard) => row.metadata_json["inline_keyboard"] = keyboard.clone(),
            None => {
                if let Some(metadata) = row.metadata_json.as_object_mut() {
                    metadata.remove("inline_keyboard");
                }
            }
        }
        drop(row);
        lock(&self.log).push(("stage".to_owned(), json!(staged_from + 1)));
        true
    }

    fn record(&self, chunk_ids: Vec<String>) -> Result<(), StoreError> {
        lock(&self.log).push(("record".to_owned(), json!(chunk_ids)));
        if self.record_fails {
            return Err(StoreError::Direction);
        }
        lock(&self.row).metadata_json["platform_message_ids"] = json!(chunk_ids);
        Ok(())
    }

    fn restore(&self, previous: &CommsMessage, staged: u64) -> bool {
        let mut row = lock(&self.row);
        if generation(&row.metadata_json) != staged {
            return false;
        }
        *row = previous.clone();
        drop(row);
        lock(&self.log).push(("restore".to_owned(), json!(staged)));
        true
    }

    fn current(&self) -> CommsMessage {
        lock(&self.row).clone()
    }
}

impl DecisionStore for Row {
    fn get_message(
        &self,
        message_id: Uuid,
    ) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        let row = self.current();
        Box::pin(ready(Ok((row.id == message_id).then_some(row))))
    }

    fn message_by_platform_id<'a>(
        &'a self,
        _channel_name: &'a str,
        _platform_message_id: &'a str,
        _platform_destination: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(ready(Ok(None)))
    }

    fn accept_callback_decision<'a>(
        &'a self,
        _decision_id: Uuid,
        _generation: u64,
        _callback: &'a CommsMessage,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(ready(Ok(None)))
    }

    fn claim_callback_reissue(
        &self,
        _message_id: Uuid,
        _generation: u64,
    ) -> BoxFut<'_, Result<bool, StoreError>> {
        Box::pin(ready(Ok(false)))
    }

    fn stage_callback_edit<'a>(
        &'a self,
        message_id: Uuid,
        generation: u64,
        content: &'a str,
        keyboard: Option<&'a Value>,
    ) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(ready(Ok(
            self.stage(message_id, generation, content, keyboard)
        )))
    }

    fn record_platform_message_ids(
        &self,
        _message_id: Uuid,
        platform_message_ids: Vec<String>,
    ) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(ready(self.record(platform_message_ids)))
    }

    fn restore_callback_edit<'a>(
        &'a self,
        previous: &'a CommsMessage,
        staged_generation: u64,
    ) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(ready(Ok(self.restore(previous, staged_generation))))
    }
}

/// No answer is ever stored: edits never read the ledger.
struct NoAnswers;

impl AnswerLedger for NoAnswers {
    fn get_answer(&self, _answer_id: Uuid) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(ready(Ok(None)))
    }

    fn consume_retry<'a>(
        &'a self,
        _answer_id: Uuid,
        _attempt: i64,
        _clicked_by: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(ready(Ok(None)))
    }

    fn mark_status_shown<'a>(
        &'a self,
        _answer_id: Uuid,
        _key: &'a str,
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(ready(Ok(())))
    }

    fn advance_answered_generation(
        &self,
        _decision_id: Uuid,
        _generation: u64,
    ) -> BoxFut<'_, Result<bool, StoreError>> {
        Box::pin(ready(Ok(false)))
    }
}

struct NoResponder;

impl Responder for NoResponder {
    fn handle_message(&self, _message: CommsMessage) -> BoxFut<'_, ()> {
        Box::pin(ready(()))
    }
}

/// The real adapter behind the decision module's publisher seam, under `LABEL`.
struct Live<'a> {
    adapter: &'a TelegramAdapter,
}

impl DecisionPublisher for Live<'_> {
    fn live_channel(&self, _channel_id: Uuid) -> BoxFut<'_, Option<ChannelConfig>> {
        Box::pin(ready(Some(channel(&json!({})))))
    }

    fn sender_label<'a>(
        &'a self,
        _channel: &'a ChannelConfig,
        _session_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<Option<String>, StoreError>> {
        Box::pin(ready(Ok(Some(LABEL.to_owned()))))
    }

    fn edit_stored_message<'a>(
        &'a self,
        edit: StoredEdit<'a>,
    ) -> BoxFut<'a, Result<(), EditError>> {
        Box::pin(self.adapter.edit_stored_message(edit))
    }
}

fn decision_row(
    api: &Api,
    root: &str,
    content: &str,
    metadata: &Value,
    record_fails: bool,
) -> Arc<Row> {
    let mut row = stored(Some(root), json!({"platform_destination": CHAT}));
    row.content = content.to_owned();
    if let (Some(fields), Some(extra)) = (row.metadata_json.as_object_mut(), metadata.as_object()) {
        fields.extend(extra.clone());
    }
    Arc::new(Row {
        row: Mutex::new(row),
        log: Arc::clone(&api.log),
        record_fails,
    })
}

fn context(row: &Arc<Row>) -> DecisionContext {
    let store: Arc<dyn DecisionStore> = Arc::clone(row) as Arc<dyn DecisionStore>;
    DecisionContext {
        store,
        answers: Arc::new(NoAnswers),
        responder: Arc::new(NoResponder),
        locks: Arc::new(DecisionLocks::new()),
    }
}

fn decision_keyboard() -> Value {
    keyboard(&[("Approve", "approve"), ("Changes", "changes")])
}

// py: test_growing_edit_publishes_new_buttons_last_on_a_recorded_chunk
// (test_telegram_decisions.py:733)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_growing_decision_edit_publishes_new_buttons_last_on_a_recorded_chunk() {
    let api = serve(telegram(300));
    let adapter = connected(&api).await;
    let row = decision_row(
        &api,
        "99",
        "Approve the design?",
        &json!({"inline_keyboard": decision_keyboard(), "callback_ttl_seconds": 30}),
        false,
    );
    let ship = keyboard(&[("Ship", "ship")]);
    let long = question(1000);

    let edited = edit_keyboard_message(
        &context(&row),
        &Live { adapter: &adapter },
        SOURCE_ID,
        &long,
        CHAT,
        Some(&ship),
    )
    .await;

    assert!(edited.is_ok(), "{edited:?}");
    assert_eq!(
        steps(&api),
        vec![
            "stage 1",
            "sendMessage",
            "record 99,300",
            "editMessageText 99",
            "editMessageReplyMarkup 300",
            "editMessageReplyMarkup 99",
        ]
    );
    let heard = calls(&api);
    assert!(heard[1].1.get("reply_markup").is_none());
    // The old buttons stay clickable, as recovery buttons, until the new ones are out.
    assert_eq!(button_data(&heard[3].1), vec![RECOVERY_DATA, RECOVERY_DATA]);
    assert_eq!(heard[5].1, json!({"chat_id": CHAT, "message_id": "99"}));
    let stored_row = row.current();
    assert_eq!(stored_row.content, long);
    assert_eq!(
        stored_row.metadata_json["platform_message_ids"],
        json!(["99", "300"])
    );
    let token = button_data(&heard[4].1).remove(0);
    let clicked = click(&adapter, &api, &token, "300").await;
    assert_eq!(clicked["callback_status"], "ok");
    assert_eq!(clicked["callback_generation"], 1);
    assert_eq!(clicked["callback_source_id"], json!(SOURCE_ID.to_string()));
}

// py: test_failed_chunk_record_restores_the_untouched_decision (test_telegram_decisions.py:771)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_chunk_record_restores_the_untouched_decision() {
    let api = serve(telegram(99));
    let adapter = connected(&api).await;
    let metadata = json!({"inline_keyboard": decision_keyboard(), "callback_ttl_seconds": 30});
    assert_eq!(
        adapter
            .outbound(&outbound("Approve the design?", &metadata))
            .await,
        Ok(Some("99".to_owned()))
    );
    let approve_token = button_data(&calls(&api)[0].1).remove(0);
    forget(&api);
    let row = decision_row(&api, "99", "Approve the design?", &metadata, true);
    let ship = keyboard(&[("Ship", "ship")]);

    let edited = edit_keyboard_message(
        &context(&row),
        &Live { adapter: &adapter },
        SOURCE_ID,
        &question(1000),
        CHAT,
        Some(&ship),
    )
    .await;

    assert!(
        matches!(&edited, Err(DecisionError::Edit(EditError::NotApplied(text))) if text == RECORD_FAILED),
        "{edited:?}"
    );
    assert_ne!(RECORD_FAILED, StoreError::Direction.to_string());
    // Only the button-less added chunk went out; the decision and its buttons are intact.
    assert_eq!(
        steps(&api),
        vec!["stage 1", "sendMessage", "record 99,100", "restore 1"]
    );
    assert!(calls(&api)[1].1.get("reply_markup").is_none());
    let restored = row.current();
    assert_eq!(restored.content, "Approve the design?");
    assert_eq!(generation(&restored.metadata_json), 0);
    let clicked = click(&adapter, &api, &approve_token, "99").await;
    assert_eq!(clicked["callback_status"], "ok");
}

// py: test_partly_applied_edit_stays_staged_behind_recovery_buttons
// (test_telegram_decisions.py:800)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_partly_applied_edit_stays_staged_behind_recovery_buttons() {
    let api = serve(|method, body| match method {
        "sendMessage" => sent(300),
        "editMessageReplyMarkup" if body.get("reply_markup").is_some() => {
            declined("Bad Request: message can't be edited")
        }
        _ => Reply::Answer(200, ok()),
    });
    let adapter = connected(&api).await;
    let row = decision_row(
        &api,
        "99",
        "Approve the design?",
        &json!({"inline_keyboard": decision_keyboard(), "callback_ttl_seconds": 30}),
        false,
    );
    let ship = keyboard(&[("Ship", "ship")]);

    let edited = edit_keyboard_message(
        &context(&row),
        &Live { adapter: &adapter },
        SOURCE_ID,
        &question(1000),
        CHAT,
        Some(&ship),
    )
    .await;

    assert!(
        matches!(&edited, Err(DecisionError::Edit(EditError::Other(text))) if text == "Telegram editMessageReplyMarkup failed"),
        "{edited:?}"
    );
    assert_eq!(
        steps(&api),
        vec![
            "stage 1",
            "sendMessage",
            "record 99,300",
            "editMessageText 99",
            "editMessageReplyMarkup 300",
        ]
    );
    // Telegram shows the new text, so the row is not rolled back to the old question.
    let staged = row.current();
    assert_eq!(generation(&staged.metadata_json), 1);
    assert_eq!(
        staged.metadata_json["platform_message_ids"],
        json!(["99", "300"])
    );
    assert_eq!(
        click(&adapter, &api, RECOVERY_DATA, "99").await["callback_status"],
        "invalid"
    );
}

// py: test_refused_shrinking_edit_keeps_the_buttons_on_the_last_chunk
// (test_telegram_decisions.py:827)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_shrinking_edit_keeps_the_buttons_on_the_last_chunk() {
    let api = serve(|method, _| {
        if method == "editMessageText" {
            declined("Bad Request: message can't be edited")
        } else {
            Reply::Answer(200, ok())
        }
    });
    let adapter = connected(&api).await;
    let long = format!("Review the plan below.\n{}", "word ".repeat(1000));
    let row = decision_row(
        &api,
        "200",
        &long,
        &json!({
            "platform_message_ids": ["200", "201"],
            "inline_keyboard": keyboard(&[("Approve", "approve")]),
        }),
        false,
    );
    let ship = keyboard(&[("Ship", "ship")]);

    let edited = edit_keyboard_message(
        &context(&row),
        &Live { adapter: &adapter },
        SOURCE_ID,
        "Short now?",
        CHAT,
        Some(&ship),
    )
    .await;

    assert!(
        matches!(&edited, Err(DecisionError::Edit(EditError::NotApplied(text))) if text == "Telegram editMessageText failed: Bad Request: message can't be edited"),
        "{edited:?}"
    );
    assert_eq!(
        steps(&api),
        vec!["stage 1", "editMessageText 200", "restore 1"]
    );
    let restored = row.current();
    assert!(restored.content.starts_with("Review the plan below."));
    assert_eq!(
        restored.metadata_json["platform_message_ids"],
        json!(["200", "201"])
    );
}

// py: test_undeletable_surplus_chunk_stays_recorded (test_telegram_decisions.py:867)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undeletable_surplus_chunk_stays_recorded() {
    let api = serve(|method, _| {
        if method == "deleteMessage" {
            declined("Bad Request: message can't be deleted")
        } else {
            Reply::Answer(200, ok())
        }
    });
    let adapter = connected(&api).await;
    let long = format!("Review the plan below.\n{}", "word ".repeat(1000));
    let row = decision_row(
        &api,
        "200",
        &long,
        &json!({
            "platform_message_ids": ["200", "201"],
            "inline_keyboard": keyboard(&[("Approve", "approve")]),
        }),
        false,
    );
    let yes = keyboard(&[("Yes", "yes")]);

    let edited = edit_keyboard_message(
        &context(&row),
        &Live { adapter: &adapter },
        SOURCE_ID,
        "Short now?",
        CHAT,
        Some(&yes),
    )
    .await;

    assert!(edited.is_ok(), "{edited:?}");
    assert_eq!(
        steps(&api),
        vec!["stage 1", "editMessageText 200", "deleteMessage 201"]
    );
    assert_eq!(
        row.current().metadata_json["platform_message_ids"],
        json!(["200", "201"])
    );
}
