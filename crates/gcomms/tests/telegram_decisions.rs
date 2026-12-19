//! Durable settlement of Telegram decision-keyboard callbacks. Each test above the Rust-only
//! section is the counterpart of the same-named case in
//! `tests/communications/test_telegram_decisions.py`.
//!
//! Python drives the real inbound pipeline, callback registry, Telegram adapter, mailbox and
//! responder against PostgreSQL. Here the store, answer ledger, publisher and responder are
//! fakes that share one ordered call log, so a test can read what was written before what was
//! published. A click is built as the registry would have classified it: [`Click::stale`] is a
//! token the registry does not know (`invalid`), [`Click::token`] a live token of one
//! generation for a stored decision (`ok`). A consumed or lapsed token is clicked again as a
//! stale click. How the adapter splits an edit into Telegram calls is the publisher's concern;
//! these tests pin what the decision module hands the publisher, and the store writes around
//! it. Python's responder, mailbox and access-policy cases are ported for the part this module
//! owns: the stamped answer it returns, the status it publishes, and the retry it hands on.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::store::StoreError;
use gobby_comms::telegram_decisions::{
    self as decisions, AnswerLedger, ChunkRecorder, DecisionContext, DecisionError, DecisionLocks,
    DecisionPublisher, DecisionStore, EditError, RETRY_ANSWER_ACTION, Responder, StoredEdit,
    accept_decision_callback, edit_keyboard_message, publish_answer_status,
    settle_decision_callback,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

const CHANNEL_ID: Uuid = Uuid::from_u128(0xdddddddd_1111_4ddd_8ddd_dddddddd0001);
const REPLACEMENT_CHANNEL_ID: Uuid = Uuid::from_u128(0xdddddddd_1111_4ddd_8ddd_dddddddd0002);
const SESSION_ID: Uuid = Uuid::from_u128(0x22222222_2222_4222_8222_222222222221);
const IDENTITY_ID: Uuid = Uuid::from_u128(0x33333333_3333_4333_8333_333333333331);
const SOURCE_ID: Uuid = Uuid::from_u128(0x55555555_5555_4555_8555_555555550001);
const OTHER_ID: Uuid = Uuid::from_u128(0x55555555_5555_4555_8555_555555550002);
const LONG_ID: Uuid = Uuid::from_u128(0x55555555_5555_4555_8555_555555550003);
const ANSWER_BASE: u128 = 0xaaaaaaaa_aaaa_4aaa_8aaa_aaaaaaaa0000;
const CHANNEL: &str = "telegram";
const CHAT: &str = "2222222";
const OTHER_CHAT: &str = "3333333";
const SOURCE_MESSAGE: &str = "99";
const SENDER: &str = "1111111";
const LABEL: &str = "Lane 4 (gobby#16004)";
const QUESTION: &str = "Approve the design?";
/// A command-menu keyboard's action; any non-empty action makes a keyboard a non-decision.
const MENU_ACTION: &str = "menu_action";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn created_at() -> DateTime<Utc> {
    DateTime::from_timestamp(1_790_000_000, 0).expect("timestamp")
}

fn keyboard() -> Value {
    json!([[{"text": "Approve", "value": "approve"}, {"text": "Changes", "value": "changes"}]])
}

fn ship() -> Value {
    json!([[{"text": "Ship", "value": "ship"}]])
}

fn retry_keyboard(attempt: &str) -> Value {
    json!([[{"text": "Retry answer", "value": attempt}]])
}

/// Two Telegram chunks.
fn long_question() -> String {
    format!("Ship it?\n{}", "word ".repeat(1000))
}

fn long_prompt() -> String {
    format!("Review the plan below.\n{}", "word ".repeat(1000))
}

fn telegram_channel(id: Uuid) -> ChannelConfig {
    ChannelConfig {
        id,
        channel_type: "telegram".to_owned(),
        name: CHANNEL.to_owned(),
        enabled: true,
        config_json: Map::new(),
        webhook_secret: None,
    }
}

fn outbound(id: Uuid, platform_id: &str, content: &str, metadata: Value) -> CommsMessage {
    CommsMessage {
        id,
        channel_id: CHANNEL_ID,
        direction: Direction::Outbound,
        content: content.to_owned(),
        created_at: created_at(),
        identity_id: None,
        content_type: "text".to_owned(),
        platform_message_id: Some(platform_id.to_owned()),
        platform_thread_id: None,
        session_id: Some(SESSION_ID),
        status: "sent".to_owned(),
        error: None,
        metadata_json: metadata,
    }
}

fn source_row() -> CommsMessage {
    outbound(
        SOURCE_ID,
        SOURCE_MESSAGE,
        QUESTION,
        json!({
            "platform_destination": CHAT,
            "inline_keyboard": keyboard(),
            "callback_ttl_seconds": 30,
        }),
    )
}

fn long_row() -> CommsMessage {
    outbound(
        LONG_ID,
        "200",
        &long_prompt(),
        json!({
            "platform_destination": CHAT,
            "platform_message_ids": ["200", "201"],
            "inline_keyboard": [[{"text": "Approve", "value": "approve"}]],
        }),
    )
}

fn other_row() -> CommsMessage {
    outbound(
        OTHER_ID,
        "100",
        "Merge the migration?",
        json!({
            "platform_destination": CHAT,
            "inline_keyboard": [[{"text": "Merge", "value": "merge"}]],
        }),
    )
}

/// The call log's name for a stored row.
fn name(id: Uuid) -> &'static str {
    if id == SOURCE_ID {
        "source"
    } else if id == OTHER_ID {
        "other"
    } else if id == LONG_ID {
        "long"
    } else {
        "answer"
    }
}

fn stored_generation(row: &CommsMessage) -> u64 {
    row.metadata_json
        .get("callback_generation")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn position(ops: &[String], op: &str) -> usize {
    ops.iter()
        .position(|logged| logged == op)
        .unwrap_or_else(|| panic!("no `{op}` in {ops:?}"))
}

async fn within<F: std::future::Future>(what: &str, future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

// ---- store and ledger ------------------------------------------------------------------------

struct State {
    rows: HashMap<Uuid, CommsMessage>,
    answers: Vec<Uuid>,
    ops: Vec<String>,
    /// Whether the asking session is a comms session (its answers go to the responder).
    comms_asker: bool,
    fail_accepts: usize,
    fail_records: usize,
}

/// Python's `LocalCommunicationsStore` decision methods and `DecisionAnswerStore` over one set
/// of rows, each write the same compare-and-set as its SQL.
struct FakeComms {
    state: Mutex<State>,
    /// Signalled after every platform-id lookup.
    lookups: Notify,
}

impl FakeComms {
    fn new() -> Self {
        Self {
            state: Mutex::new(State {
                rows: HashMap::from([(SOURCE_ID, source_row())]),
                answers: Vec::new(),
                ops: Vec::new(),
                comms_asker: true,
                fail_accepts: 0,
                fail_records: 0,
            }),
            lookups: Notify::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn log(&self, op: String) {
        self.state().ops.push(op);
    }

    fn ops(&self) -> Vec<String> {
        self.state().ops.clone()
    }

    fn clear_ops(&self) {
        self.state().ops.clear();
    }

    fn insert(&self, row: CommsMessage) {
        self.state().rows.insert(row.id, row);
    }

    fn row(&self, id: Uuid) -> CommsMessage {
        self.state().rows.get(&id).cloned().expect("stored row")
    }

    fn meta(&self, id: Uuid) -> Value {
        self.row(id).metadata_json
    }

    fn set_meta(&self, id: Uuid, key: &str, value: Value) {
        let mut state = self.state();
        let row = state.rows.get_mut(&id).expect("stored row");
        row.metadata_json[key] = value;
    }

    fn remove_meta(&self, id: Uuid, key: &str) {
        let mut state = self.state();
        let row = state.rows.get_mut(&id).expect("stored row");
        row.metadata_json
            .as_object_mut()
            .expect("object metadata")
            .remove(key);
    }

    fn answers(&self) -> Vec<CommsMessage> {
        let state = self.state();
        state
            .answers
            .iter()
            .filter_map(|id| state.rows.get(id).cloned())
            .collect()
    }

    fn set_comms_asker(&self, comms_asker: bool) {
        self.state().comms_asker = comms_asker;
    }

    fn fail_next_accept(&self) {
        self.state().fail_accepts += 1;
    }

    fn fail_next_record(&self) {
        self.state().fail_records += 1;
    }
}

fn on_platform(row: &CommsMessage, channel_name: &str, platform_id: &str, chat: &str) -> bool {
    let meta = &row.metadata_json;
    let chunk = meta
        .get("platform_message_ids")
        .and_then(Value::as_array)
        .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(platform_id)));
    channel_name == CHANNEL
        && row.channel_id == CHANNEL_ID
        && (row.platform_message_id.as_deref() == Some(platform_id) || chunk)
        && meta.get("platform_destination").and_then(Value::as_str) == Some(chat)
}

impl DecisionStore for FakeComms {
    fn get_message(
        &self,
        message_id: Uuid,
    ) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state.ops.push(format!("get_message {}", name(message_id)));
            Ok(state.rows.get(&message_id).cloned())
        })
    }

    fn message_by_platform_id<'a>(
        &'a self,
        channel_name: &'a str,
        platform_message_id: &'a str,
        platform_destination: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let found = {
                let mut state = self.state();
                state.ops.push(format!(
                    "lookup {platform_message_id}@{platform_destination}"
                ));
                state
                    .rows
                    .values()
                    .find(|row| {
                        on_platform(row, channel_name, platform_message_id, platform_destination)
                    })
                    .cloned()
            };
            self.lookups.notify_one();
            Ok(found)
        })
    }

    fn accept_callback_decision<'a>(
        &'a self,
        decision_id: Uuid,
        generation: u64,
        callback: &'a CommsMessage,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state
                .ops
                .push(format!("accept {} gen={generation}", name(decision_id)));
            let open = state.rows.get(&decision_id).is_some_and(|row| {
                row.metadata_json.get("callback_state").is_none()
                    && stored_generation(row) == generation
            });
            if !open {
                return Ok(None);
            }
            if state.fail_accepts > 0 {
                // The transaction rolls back: nothing was written.
                state.fail_accepts -= 1;
                return Err(StoreError::Direction);
            }
            let offset = u128::try_from(state.answers.len()).expect("count") + 1;
            let answer_id = Uuid::from_u128(ANSWER_BASE + offset);
            let stamp = if state.comms_asker {
                json!({
                    "answer_delivery": "responder",
                    "answer_outcome": "pending",
                    "answer_attempt": 1,
                })
            } else {
                json!({"answer_delivery": "mailbox"})
            };
            let mut answer = callback.clone();
            answer.id = answer_id;
            for (key, value) in stamp.as_object().expect("stamp") {
                answer.metadata_json[key.as_str()] = value.clone();
            }
            if let Some(decision) = state.rows.get_mut(&decision_id) {
                decision.metadata_json["callback_state"] = json!("answered");
                decision.metadata_json["callback_answer_id"] = json!(answer_id.to_string());
            }
            state.rows.insert(answer_id, answer.clone());
            state.answers.push(answer_id);
            Ok(Some(answer))
        })
    }

    fn claim_callback_reissue(
        &self,
        message_id: Uuid,
        generation: u64,
    ) -> BoxFut<'_, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state
                .ops
                .push(format!("claim {} gen={generation}", name(message_id)));
            let Some(row) = state.rows.get_mut(&message_id) else {
                return Ok(false);
            };
            if row.metadata_json.get("callback_state").is_some()
                || stored_generation(row) != generation
            {
                return Ok(false);
            }
            row.metadata_json["callback_generation"] = json!(generation + 1);
            Ok(true)
        })
    }

    fn stage_callback_edit<'a>(
        &'a self,
        message_id: Uuid,
        generation: u64,
        content: &'a str,
        keyboard: Option<&'a Value>,
    ) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state
                .ops
                .push(format!("stage {} gen={generation}", name(message_id)));
            let Some(row) = state.rows.get_mut(&message_id) else {
                return Ok(false);
            };
            let closed = row.metadata_json.get("callback_state").is_some();
            if stored_generation(row) != generation || (keyboard.is_some() && closed) {
                return Ok(false);
            }
            content.clone_into(&mut row.content);
            if let Some(keyboard) = keyboard {
                row.metadata_json["inline_keyboard"] = keyboard.clone();
            } else if !closed {
                row.metadata_json["callback_state"] = json!("superseded");
            }
            row.metadata_json["callback_generation"] = json!(generation + 1);
            Ok(true)
        })
    }

    fn record_platform_message_ids(
        &self,
        message_id: Uuid,
        platform_message_ids: Vec<String>,
    ) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state.ops.push(format!(
                "record {} {}",
                name(message_id),
                platform_message_ids.join(",")
            ));
            if state.fail_records > 0 {
                state.fail_records -= 1;
                return Err(StoreError::Direction);
            }
            if let Some(row) = state.rows.get_mut(&message_id) {
                row.metadata_json["platform_message_ids"] = json!(platform_message_ids);
            }
            Ok(())
        })
    }

    fn restore_callback_edit<'a>(
        &'a self,
        previous: &'a CommsMessage,
        staged_generation: u64,
    ) -> BoxFut<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state.ops.push(format!(
                "restore {} gen={staged_generation}",
                name(previous.id)
            ));
            let Some(row) = state.rows.get_mut(&previous.id) else {
                return Ok(false);
            };
            if stored_generation(row) != staged_generation {
                return Ok(false);
            }
            row.content.clone_from(&previous.content);
            let metadata = row.metadata_json.as_object_mut().expect("object metadata");
            for key in ["inline_keyboard", "callback_state", "callback_generation"] {
                metadata.remove(key);
                if let Some(value) = previous.metadata_json.get(key) {
                    metadata.insert(key.to_owned(), value.clone());
                }
            }
            Ok(true)
        })
    }
}

impl AnswerLedger for FakeComms {
    fn get_answer(&self, answer_id: Uuid) -> BoxFut<'_, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state.ops.push("get_answer".to_owned());
            Ok(state.rows.get(&answer_id).cloned())
        })
    }

    fn consume_retry<'a>(
        &'a self,
        answer_id: Uuid,
        attempt: i64,
        clicked_by: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state
                .ops
                .push(format!("consume attempt={attempt} by={clicked_by}"));
            let Some(row) = state.rows.get_mut(&answer_id) else {
                return Ok(None);
            };
            let retryable = matches!(row.answer_outcome(), Some("failed" | "in_doubt"));
            let current = row
                .metadata_json
                .get("answer_attempt")
                .and_then(Value::as_i64);
            if !retryable || current != Some(attempt) {
                return Ok(None);
            }
            row.metadata_json["answer_outcome"] = json!("pending");
            row.metadata_json["answer_attempt"] = json!(attempt + 1);
            row.metadata_json["answer_retry_clicked_by"] = json!(clicked_by);
            Ok(Some(row.clone()))
        })
    }

    fn mark_status_shown<'a>(
        &'a self,
        answer_id: Uuid,
        key: &'a str,
    ) -> BoxFut<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state.ops.push(format!("shown {key}"));
            if let Some(row) = state.rows.get_mut(&answer_id) {
                row.metadata_json["answer_status_shown"] = json!(key);
            }
            Ok(())
        })
    }

    fn advance_answered_generation(
        &self,
        decision_id: Uuid,
        generation: u64,
    ) -> BoxFut<'_, Result<bool, StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state
                .ops
                .push(format!("advance {} gen={generation}", name(decision_id)));
            let Some(row) = state.rows.get_mut(&decision_id) else {
                return Ok(false);
            };
            let answered = row.metadata_json.get("callback_state") == Some(&json!("answered"));
            if !answered || stored_generation(row) != generation {
                return Ok(false);
            }
            row.metadata_json["callback_generation"] = json!(generation + 1);
            Ok(true)
        })
    }
}

// ---- publisher -------------------------------------------------------------------------------

/// One `edit_stored_message` call as the decision module made it.
#[derive(Debug, Clone, PartialEq)]
struct Published {
    source: Uuid,
    source_metadata: Value,
    content: String,
    chat_id: String,
    sender_label: Option<String>,
    keyboard: Option<Value>,
    generation: u64,
}

/// What the fake adapter does with one edit: record chunk ids first, then answer `result`.
struct Step {
    record: Option<Vec<String>>,
    result: Result<(), EditError>,
}

impl Step {
    fn ok() -> Self {
        Self {
            record: None,
            result: Ok(()),
        }
    }

    fn fail(error: EditError) -> Self {
        Self {
            record: None,
            result: Err(error),
        }
    }

    fn recording(chunk_ids: &[&str]) -> Self {
        Self {
            record: Some(chunk_ids.iter().map(|id| (*id).to_owned()).collect()),
            result: Ok(()),
        }
    }

    fn then(self, result: Result<(), EditError>) -> Self {
        Self { result, ..self }
    }
}

type Plan = Arc<dyn Fn(&Published) -> Step + Send + Sync>;

/// Holds the next edit after it is recorded until released.
struct Gate {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

/// The manager's live channels and sender label, and the Telegram adapter's in-place edit.
struct FakePublisher {
    comms: Arc<FakeComms>,
    channels: Mutex<Vec<ChannelConfig>>,
    published: Mutex<Vec<Published>>,
    plan: Mutex<Plan>,
    gate: Mutex<Option<Gate>>,
}

impl FakePublisher {
    fn new(comms: Arc<FakeComms>) -> Self {
        let plan: Plan = Arc::new(|_: &Published| Step::ok());
        Self {
            comms,
            channels: Mutex::new(vec![telegram_channel(CHANNEL_ID)]),
            published: Mutex::new(Vec::new()),
            plan: Mutex::new(plan),
            gate: Mutex::new(None),
        }
    }

    fn plan(&self, plan: impl Fn(&Published) -> Step + Send + Sync + 'static) {
        let plan: Plan = Arc::new(plan);
        *lock(&self.plan) = plan;
    }

    fn set_channels(&self, channels: Vec<ChannelConfig>) {
        *lock(&self.channels) = channels;
    }

    fn published(&self) -> Vec<Published> {
        lock(&self.published).clone()
    }

    fn last(&self) -> Published {
        self.published().pop().expect("a publish")
    }

    /// Holds the next edit; the first notify fires when it starts, the second releases it.
    fn gate(&self) -> (Arc<Notify>, Arc<Notify>) {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *lock(&self.gate) = Some(Gate {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        (entered, release)
    }
}

impl DecisionPublisher for FakePublisher {
    fn live_channel(&self, channel_id: Uuid) -> BoxFut<'_, Option<ChannelConfig>> {
        Box::pin(async move {
            lock(&self.channels)
                .iter()
                .find(|channel| channel.id == channel_id)
                .cloned()
        })
    }

    fn sender_label<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        _session_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<Option<String>, StoreError>> {
        Box::pin(async move { Ok((channel.channel_type == "telegram").then(|| LABEL.to_owned())) })
    }

    fn edit_stored_message<'a>(
        &'a self,
        edit: StoredEdit<'a>,
    ) -> BoxFut<'a, Result<(), EditError>> {
        Box::pin(async move {
            let published = Published {
                source: edit.source.id,
                source_metadata: edit.source.metadata_json.clone(),
                content: edit.content.to_owned(),
                chat_id: edit.chat_id.to_owned(),
                sender_label: edit.sender_label.map(str::to_owned),
                keyboard: edit.inline_keyboard.cloned(),
                generation: edit.callback_generation,
            };
            self.comms.log(format!(
                "publish {} gen={}",
                name(published.source),
                published.generation
            ));
            lock(&self.published).push(published.clone());
            let plan = Arc::clone(&lock(&self.plan));
            let step = plan(&published);
            let gate = lock(&self.gate).take();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            if let Some(chunk_ids) = step.record {
                let recorded = ChunkRecorder::record(edit.record_chunk_ids, chunk_ids).await;
                if let Err(error) = recorded {
                    // The adapter reports an unrecorded chunk as an edit that changed nothing.
                    return Err(EditError::NotApplied(error.to_string()));
                }
            }
            if step.result.is_ok() && published.keyboard.is_some() {
                self.comms.log(format!(
                    "attach {} gen={}",
                    name(published.source),
                    published.generation
                ));
            }
            step.result
        })
    }
}

// ---- responder -------------------------------------------------------------------------------

/// One message the decision module handed the responder, and whether the decision's lock was
/// free at that moment.
#[derive(Clone)]
struct Handoff {
    message: CommsMessage,
    lock_free: bool,
}

struct FakeResponder {
    comms: Arc<FakeComms>,
    locks: Arc<DecisionLocks>,
    handoffs: Mutex<Vec<Handoff>>,
}

impl FakeResponder {
    fn handoffs(&self) -> Vec<Handoff> {
        lock(&self.handoffs).clone()
    }
}

impl Responder for FakeResponder {
    fn handle_message(&self, message: CommsMessage) -> BoxFut<'_, ()> {
        Box::pin(async move {
            let lock_free = self.locks.for_decision(SOURCE_ID).try_lock().is_ok();
            self.comms.log("handle_message".to_owned());
            lock(&self.handoffs).push(Handoff { message, lock_free });
        })
    }
}

// ---- clicks and the inbound path ---------------------------------------------------------------

/// A callback as the registry classified it.
struct Click {
    query: String,
    content: String,
    metadata: Map<String, Value>,
}

impl Click {
    /// A token the registry does not know, clicked on the source decision's message.
    fn stale(query: &str) -> Self {
        let mut metadata = Map::new();
        for (key, value) in [
            ("chat_id", json!(CHAT)),
            ("callback_status", json!("invalid")),
            ("callback_generation", json!(0)),
            ("callback_source_message_id", json!(SOURCE_MESSAGE)),
            ("external_user_id", json!(SENDER)),
        ] {
            metadata.insert(key.to_owned(), value);
        }
        Self {
            query: query.to_owned(),
            content: String::new(),
            metadata,
        }
    }

    /// A live token of `generation` for the stored decision `source`.
    fn token(source: Uuid, generation: u64, value: &str, query: &str) -> Self {
        let mut click = Self::stale(query)
            .with("callback_status", json!("ok"))
            .with("callback_generation", json!(generation))
            .with("callback_value", json!(value))
            .with("callback_source_id", json!(source.to_string()));
        value.clone_into(&mut click.content);
        click
    }

    fn with(mut self, key: &str, value: Value) -> Self {
        self.metadata.insert(key.to_owned(), value);
        self
    }

    fn without(mut self, key: &str) -> Self {
        self.metadata.remove(key);
        self
    }

    fn on_message(self, platform_id: &str) -> Self {
        self.with("callback_source_message_id", json!(platform_id))
    }

    fn in_chat(self, chat: &str) -> Self {
        self.with("chat_id", json!(chat))
    }

    /// The metadata the built click will carry.
    fn clone_metadata(&self) -> Value {
        Value::Object(self.metadata.clone())
    }

    fn build(self) -> CommsMessage {
        CommsMessage {
            id: Uuid::nil(),
            channel_id: CHANNEL_ID,
            direction: Direction::Inbound,
            content: self.content,
            created_at: created_at(),
            identity_id: Some(IDENTITY_ID),
            content_type: "callback".to_owned(),
            platform_message_id: Some(format!("callback:{}", self.query)),
            platform_thread_id: None,
            session_id: Some(SESSION_ID),
            status: "received".to_owned(),
            error: None,
            metadata_json: Value::Object(self.metadata),
        }
    }
}

/// A Retry answer press on the source decision for attempt 1.
fn retry_click(generation: u64, query: &str) -> Click {
    Click::token(SOURCE_ID, generation, "1", query)
        .with("callback_action", json!(RETRY_ANSWER_ACTION))
}

fn status_of(click: &CommsMessage, answer: Option<&CommsMessage>) -> String {
    answer.unwrap_or(click).metadata_json["callback_status"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// What the inbound path did with one click.
struct Handled {
    message: CommsMessage,
    routed: bool,
    answer: Option<CommsMessage>,
}

impl Handled {
    fn status(&self) -> String {
        status_of(&self.message, self.answer.as_ref())
    }
}

struct Fixture {
    comms: Arc<FakeComms>,
    publisher: Arc<FakePublisher>,
    responder: Arc<FakeResponder>,
    ctx: DecisionContext,
    channel: ChannelConfig,
}

fn fixture() -> Fixture {
    let comms = Arc::new(FakeComms::new());
    let locks = Arc::new(DecisionLocks::new());
    let publisher = Arc::new(FakePublisher::new(Arc::clone(&comms)));
    let responder = Arc::new(FakeResponder {
        comms: Arc::clone(&comms),
        locks: Arc::clone(&locks),
        handoffs: Mutex::new(Vec::new()),
    });
    let ctx = DecisionContext {
        store: Arc::clone(&comms) as Arc<dyn DecisionStore>,
        answers: Arc::clone(&comms) as Arc<dyn AnswerLedger>,
        responder: Arc::clone(&responder) as Arc<dyn Responder>,
        locks,
    };
    Fixture {
        comms,
        publisher,
        responder,
        ctx,
        channel: telegram_channel(CHANNEL_ID),
    }
}

impl Fixture {
    fn telegram(&self) -> &dyn DecisionPublisher {
        &*self.publisher
    }

    async fn settle(&self, click: &mut CommsMessage) -> bool {
        settle_decision_callback(&self.ctx, &self.channel, Some(self.telegram()), click)
            .await
            .expect("settle")
    }

    async fn accept(&self, click: &mut CommsMessage) -> Option<CommsMessage> {
        accept_decision_callback(&self.ctx, Some(self.telegram()), click)
            .await
            .expect("accept")
    }

    /// Python's inbound path for one callback: settle, then accept a tagged decision click.
    async fn handle(&self, click: Click) -> Handled {
        let mut message = click.build();
        if !self.settle(&mut message).await {
            return Handled {
                message,
                routed: false,
                answer: None,
            };
        }
        if message.metadata_json.get("callback_decision_id").is_none() {
            return Handled {
                message,
                routed: true,
                answer: None,
            };
        }
        let answer = self.accept(&mut message).await;
        Handled {
            routed: answer.is_some(),
            message,
            answer,
        }
    }

    /// A restart-lost click: the source decision is republished at generation 1.
    async fn reissue(&self) {
        let handled = self.handle(Click::stale("q-0")).await;
        assert_eq!(handled.status(), "reissued");
        assert_eq!(self.generation_of(SOURCE_ID), 1);
    }

    async fn edit(
        &self,
        message_id: Uuid,
        content: &str,
        keyboard: Option<&Value>,
    ) -> Result<(), DecisionError> {
        edit_keyboard_message(
            &self.ctx,
            self.telegram(),
            message_id,
            content,
            CHAT,
            keyboard,
        )
        .await
    }

    async fn show_status(&self, answer_id: Uuid) -> Result<(), DecisionError> {
        let answer = self.comms.row(answer_id);
        publish_answer_status(&self.ctx, self.telegram(), &answer).await
    }

    /// Reissues the source decision, answers it with `approve` at generation 1, and records
    /// the answer's delivery outcome as the responder would.
    async fn answered_with(&self, outcome: &str) -> Uuid {
        self.reissue().await;
        let handled = self
            .handle(Click::token(SOURCE_ID, 1, "approve", "q-ok"))
            .await;
        let answer = handled.answer.expect("accepted answer");
        self.comms
            .set_meta(answer.id, "answer_outcome", json!(outcome));
        answer.id
    }

    fn generation_of(&self, id: Uuid) -> u64 {
        stored_generation(&self.comms.row(id))
    }

    fn state_of(&self, id: Uuid) -> Option<String> {
        self.comms.meta(id)["callback_state"]
            .as_str()
            .map(str::to_owned)
    }
}

// ---- keyboard settlement ---------------------------------------------------------------------

// py: test_missing_decision_channel_refuses_edit_and_restores_source
#[tokio::test]
async fn missing_decision_channel_refuses_edit_and_restores_source() {
    // Python's `recreated` parameter: no channel at all, or a channel of the same name
    // recreated under a new id.
    for recreated in [false, true] {
        let fx = fixture();
        let channels = if recreated {
            vec![telegram_channel(REPLACEMENT_CHANNEL_ID)]
        } else {
            Vec::new()
        };
        fx.publisher.set_channels(channels);

        let error = fx
            .edit(SOURCE_ID, "Ship it?", Some(&ship()))
            .await
            .expect_err("no live channel");

        assert!(
            matches!(error, DecisionError::Edit(EditError::ChannelNotFound(id)) if id == CHANNEL_ID),
            "{error:?}"
        );
        assert!(fx.publisher.published().is_empty());
        let restored = fx.comms.row(SOURCE_ID);
        assert_eq!(restored.content, QUESTION);
        assert_eq!(restored.metadata_json["inline_keyboard"], keyboard());
        assert_eq!(stored_generation(&restored), 0);
        let ops = fx.comms.ops();
        assert!(position(&ops, "stage source gen=0") < position(&ops, "restore source gen=1"));
    }
}

// py: test_restart_lost_click_reissues_buttons_that_route_once_to_original_session
#[tokio::test]
async fn restart_lost_click_reissues_buttons_that_route_once_to_original_session() {
    let fx = fixture();

    let handled = fx.handle(Click::stale("q-stale")).await;

    assert!(!handled.routed);
    assert_eq!(handled.status(), "reissued");
    let republished = fx.publisher.last();
    assert_eq!(republished.source, SOURCE_ID);
    assert_eq!(republished.content, QUESTION);
    assert_eq!(republished.chat_id, CHAT);
    assert_eq!(republished.sender_label.as_deref(), Some(LABEL));
    assert_eq!(republished.keyboard, Some(keyboard()));
    assert_eq!(republished.generation, 1);
    assert_eq!(fx.state_of(SOURCE_ID), None);
    assert_eq!(fx.generation_of(SOURCE_ID), 1);
    // The generation is written before Telegram is asked to show it.
    let ops = fx.comms.ops();
    assert!(position(&ops, "claim source gen=0") < position(&ops, "publish source gen=1"));

    let routed = fx
        .handle(Click::token(SOURCE_ID, 1, "approve", "q-ok"))
        .await;
    assert!(routed.routed);
    assert_eq!(routed.status(), "ok");
    assert_eq!(
        routed.message.metadata_json["callback_decision_id"],
        json!(SOURCE_ID.to_string())
    );
    let answer = routed.answer.expect("accepted answer");
    assert_eq!(answer.session_id, Some(SESSION_ID));
    assert_eq!(answer.content, "approve");
    // The fixture's asker is a comms session: the responder delivers.
    assert_eq!(answer.metadata_json["answer_delivery"], json!("responder"));
    assert_eq!(fx.state_of(SOURCE_ID).as_deref(), Some("answered"));
    assert_eq!(
        fx.comms.meta(SOURCE_ID)["callback_answer_id"],
        json!(answer.id.to_string())
    );

    // The sibling button is still a live token, but the decision is closed.
    let second = fx
        .handle(Click::token(SOURCE_ID, 1, "changes", "q-2"))
        .await;
    assert!(!second.routed);
    assert_eq!(second.status(), "answered");
    assert_eq!(fx.comms.answers().len(), 1);

    // A later stale click cannot revive the answered decision.
    let late = fx.handle(Click::stale("q-late")).await;
    assert_eq!(late.status(), "answered");
    assert_eq!(fx.publisher.published().len(), 1);
}

// py: test_failed_answer_persistence_leaves_decision_pending
#[tokio::test]
async fn failed_answer_persistence_leaves_decision_pending() {
    // Python fails either the answer insert or the mailbox insert; both sit in the one
    // transaction behind `accept_callback_decision`, so one injected failure covers both.
    let fx = fixture();
    fx.reissue().await;
    fx.comms.fail_next_accept();

    let mut click = Click::token(SOURCE_ID, 1, "approve", "q-ok").build();
    assert!(fx.settle(&mut click).await);
    let failed = accept_decision_callback(&fx.ctx, Some(fx.telegram()), &mut click).await;

    assert!(matches!(failed, Err(DecisionError::Store(_))), "{failed:?}");
    assert_eq!(fx.state_of(SOURCE_ID), None);
    assert!(fx.comms.answers().is_empty());

    // The redelivered click's token was consumed, so it reissues; the fresh buttons then
    // answer the still-pending decision exactly once.
    let retry = fx.handle(Click::stale("q-ok")).await;
    assert_eq!(retry.status(), "reissued");
    assert_eq!(fx.publisher.last().generation, 2);
    let routed = fx
        .handle(Click::token(SOURCE_ID, 2, "approve", "q-ok2"))
        .await;
    assert!(routed.routed);
    assert_eq!(fx.state_of(SOURCE_ID).as_deref(), Some("answered"));
    assert_eq!(fx.comms.answers().len(), 1);
}

// py: test_concurrent_answers_route_exactly_once
#[tokio::test]
async fn concurrent_answers_route_exactly_once() {
    let fx = fixture();
    fx.reissue().await;
    let mut first = Click::token(SOURCE_ID, 1, "approve", "q-a").build();
    let mut second = Click::token(SOURCE_ID, 1, "changes", "q-b").build();
    assert!(fx.settle(&mut first).await);
    assert!(fx.settle(&mut second).await);

    let (a, b) = tokio::join!(fx.accept(&mut first), fx.accept(&mut second));

    let mut statuses = [
        status_of(&first, a.as_ref()),
        status_of(&second, b.as_ref()),
    ];
    statuses.sort();
    assert_eq!(statuses, ["answered", "ok"]);
    assert_eq!([a.is_some(), b.is_some()].iter().filter(|x| **x).count(), 1);
    assert_eq!(fx.comms.answers().len(), 1);
}

// py: test_live_token_sent_from_another_decision_cannot_answer_it
#[tokio::test]
async fn live_token_sent_from_another_decision_cannot_answer_it() {
    let fx = fixture();
    fx.comms.insert(other_row());
    fx.reissue().await;

    // A client replays the design decision's live token from the migration message; the
    // registry refuses the crossing as invalid without consuming the token.
    let crossed = fx.handle(Click::stale("q-crossed").on_message("100")).await;

    assert!(!crossed.routed);
    assert!(fx.comms.ops().contains(&format!("lookup 100@{CHAT}")));
    assert!(fx.comms.answers().is_empty());
    assert_eq!(fx.state_of(OTHER_ID), None);
    assert_eq!(fx.state_of(SOURCE_ID), None);
    // The real click still answers its own decision.
    let routed = fx
        .handle(Click::token(SOURCE_ID, 1, "approve", "q-ok"))
        .await;
    assert_eq!(routed.answer.expect("accepted answer").content, "approve");
}

// py: test_long_decision_is_republished_in_place_and_answered_once
#[tokio::test]
async fn long_decision_is_republished_in_place_and_answered_once() {
    let fx = fixture();
    fx.comms.insert(long_row());

    // After a restart, the expired button sits on the second chunk.
    let stale = fx.handle(Click::stale("q-stale").on_message("201")).await;

    assert_eq!(stale.status(), "reissued");
    let republished = fx.publisher.last();
    assert_eq!(republished.source, LONG_ID);
    assert!(republished.content.starts_with("Review the plan below."));
    // Every recorded chunk is handed to the adapter, so it edits them in place.
    assert_eq!(
        republished.source_metadata["platform_message_ids"],
        json!(["200", "201"])
    );
    assert_eq!(
        republished.keyboard,
        Some(json!([[{"text": "Approve", "value": "approve"}]]))
    );
    assert_eq!(republished.generation, 1);

    let routed = fx
        .handle(Click::token(LONG_ID, 1, "approve", "q-ok").on_message("201"))
        .await;
    assert!(routed.routed);
    assert_eq!(
        routed.answer.expect("accepted answer").session_id,
        Some(SESSION_ID)
    );
    assert_eq!(fx.state_of(LONG_ID).as_deref(), Some("answered"));
    assert_eq!(
        fx.comms.meta(LONG_ID)["platform_message_ids"],
        json!(["200", "201"])
    );
    let again = fx.handle(Click::stale("q-again").on_message("201")).await;
    assert_eq!(again.status(), "answered");
}

// py: test_stale_click_waiting_on_an_edit_cannot_revive_the_old_keyboard
#[tokio::test(start_paused = true)]
async fn stale_click_waiting_on_an_edit_cannot_revive_the_old_keyboard() {
    let fx = fixture();
    let (entered, release) = fx.publisher.gate();
    let replacement = ship();

    let edit = fx.edit(SOURCE_ID, "Ship it?", Some(&replacement));
    let stale = async {
        within("the edit to start publishing", entered.notified()).await;
        fx.handle(Click::stale("q-stale")).await
    };
    let contended = async {
        within("the stale click's lookup", fx.comms.lookups.notified()).await;
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        // The stale click found its decision but waits on the edit's lock to read it.
        let ops = fx.comms.ops();
        let lookup = position(&ops, &format!("lookup {SOURCE_MESSAGE}@{CHAT}"));
        assert!(
            !ops[lookup..].iter().any(|op| op.starts_with("get_message")),
            "the stale click read the decision while the edit held its lock: {ops:?}"
        );
        release.notify_one();
    };
    let (edited, handled, ()) = tokio::join!(edit, stale, contended);

    edited.expect("edit");
    // The stale click waited for the edit, then republished the edited keyboard.
    assert_eq!(handled.status(), "reissued");
    let republished = fx.publisher.last();
    assert_eq!(republished.content, "Ship it?");
    assert_eq!(republished.keyboard, Some(ship()));
    assert_eq!(republished.generation, 2);
    assert_eq!(fx.comms.meta(SOURCE_ID)["inline_keyboard"], replacement);
    assert_eq!(fx.generation_of(SOURCE_ID), 2);
}

// py: test_answer_to_a_replaced_keyboard_republishes_the_current_one
#[tokio::test]
async fn answer_to_a_replaced_keyboard_republishes_the_current_one() {
    let fx = fixture();
    fx.reissue().await;
    let mut resolved = Click::token(SOURCE_ID, 1, "approve", "q-ok").build();
    assert!(fx.settle(&mut resolved).await);

    fx.edit(SOURCE_ID, "Ship it?", Some(&ship()))
        .await
        .expect("edit");
    let accepted = fx.accept(&mut resolved).await;

    assert!(accepted.is_none());
    assert_eq!(status_of(&resolved, None), "reissued");
    let republished = fx.publisher.last();
    assert_eq!(republished.keyboard, Some(ship()));
    assert_eq!(republished.generation, 3);
    assert!(fx.comms.answers().is_empty());
    assert_eq!(fx.state_of(SOURCE_ID), None);
    assert_eq!(fx.generation_of(SOURCE_ID), 3);
}

// py: test_failed_reissue_reports_retry_and_the_next_click_repairs_it
#[tokio::test]
async fn failed_reissue_reports_retry_and_the_next_click_repairs_it() {
    let fx = fixture();
    let failing = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&failing);
    fx.publisher.plan(move |_| {
        if flag.load(Ordering::SeqCst) {
            Step::fail(EditError::Other(
                "editMessageText failed: Bad Request".to_owned(),
            ))
        } else {
            Step::ok()
        }
    });

    let handled = fx.handle(Click::stale("q-1")).await;

    // The generation advanced before the publish failed; Telegram still shows generation 0.
    assert_eq!(handled.status(), "retry");
    assert_eq!(fx.generation_of(SOURCE_ID), 1);

    failing.store(false, Ordering::SeqCst);
    let retried = fx.handle(Click::stale("q-2")).await;
    assert_eq!(retried.status(), "reissued");
    assert_eq!(fx.publisher.last().generation, 2);
    let routed = fx
        .handle(Click::token(SOURCE_ID, 2, "approve", "q-ok"))
        .await;
    assert!(routed.routed);
    assert_eq!(fx.state_of(SOURCE_ID).as_deref(), Some("answered"));
}

/// Refuses every edit whose text is not the original question, as Telegram refuses a message
/// that can no longer be edited.
fn refuse_new_text(published: &Published) -> Step {
    if published.content == QUESTION {
        Step::ok()
    } else {
        Step::fail(EditError::NotApplied(
            "editMessageText failed: Bad Request: message can't be edited".to_owned(),
        ))
    }
}

// py: test_refused_keyboard_edit_restores_the_live_decision
#[tokio::test]
async fn refused_keyboard_edit_restores_the_live_decision() {
    let fx = fixture();
    fx.publisher.plan(refuse_new_text);
    fx.reissue().await;

    let error = fx
        .edit(SOURCE_ID, "Ship it?", Some(&ship()))
        .await
        .expect_err("refused edit");

    assert!(
        matches!(&error, DecisionError::Edit(EditError::NotApplied(text)) if text.contains("editMessageText failed")),
        "{error:?}"
    );
    let restored = fx.comms.row(SOURCE_ID);
    assert_eq!(restored.content, QUESTION);
    assert_eq!(restored.metadata_json["inline_keyboard"], keyboard());
    assert_eq!(stored_generation(&restored), 1);
    let ops = fx.comms.ops();
    let staged = position(&ops, "stage source gen=1");
    assert!(staged < position(&ops, "publish source gen=2"));
    assert!(position(&ops, "publish source gen=2") < position(&ops, "restore source gen=2"));
    let routed = fx
        .handle(Click::token(SOURCE_ID, 1, "approve", "q-ok"))
        .await;
    assert_eq!(routed.status(), "ok");
    assert_eq!(routed.answer.expect("accepted answer").content, "approve");
}

// py: test_ambiguous_keyboard_edit_failure_keeps_the_staged_keyboard
#[tokio::test]
async fn ambiguous_keyboard_edit_failure_keeps_the_staged_keyboard() {
    let fx = fixture();
    let dropped = AtomicBool::new(false);
    fx.publisher.plan(move |published| {
        if published.content == "Ship it?" && !dropped.swap(true, Ordering::SeqCst) {
            Step::fail(EditError::Other("connection reset".to_owned()))
        } else {
            Step::ok()
        }
    });
    fx.reissue().await;

    let error = fx
        .edit(SOURCE_ID, "Ship it?", Some(&ship()))
        .await
        .expect_err("dropped edit");

    assert!(
        matches!(&error, DecisionError::Edit(EditError::Other(text)) if text == "connection reset"),
        "{error:?}"
    );
    // Telegram may have applied the edit, so the row stays at the staged keyboard.
    assert_eq!(fx.generation_of(SOURCE_ID), 2);
    assert!(!fx.comms.ops().iter().any(|op| op.starts_with("restore")));
    let old = fx
        .handle(Click::token(SOURCE_ID, 1, "approve", "q-old"))
        .await;
    assert_eq!(old.status(), "reissued");
    assert!(!old.routed);
    // The new choices go out with the new question, whichever text Telegram held.
    let republished = fx.publisher.last();
    assert_eq!(republished.content, "Ship it?");
    assert_eq!(republished.keyboard, Some(ship()));
    assert_eq!(republished.generation, 3);
    let routed = fx.handle(Click::token(SOURCE_ID, 3, "ship", "q-ok")).await;
    assert_eq!(routed.answer.expect("accepted answer").content, "ship");
    assert_eq!(fx.state_of(SOURCE_ID).as_deref(), Some("answered"));

    let published = fx.publisher.published().len();
    let closed = fx
        .edit(SOURCE_ID, "Ship it again?", Some(&ship()))
        .await
        .expect_err("closed decision");
    assert!(
        matches!(&closed, DecisionError::Closed { state, .. } if state == "answered"),
        "{closed:?}"
    );
    assert!(
        closed
            .to_string()
            .contains("is answered; send a new decision")
    );
    assert_eq!(fx.publisher.published().len(), published);
    assert_eq!(fx.state_of(SOURCE_ID).as_deref(), Some("answered"));
}

// py: test_refused_button_removal_keeps_the_decision_pending
#[tokio::test]
async fn refused_button_removal_keeps_the_decision_pending() {
    let fx = fixture();
    fx.publisher.plan(refuse_new_text);
    fx.reissue().await;

    let error = fx
        .edit(SOURCE_ID, "Withdrawn", None)
        .await
        .expect_err("refused edit");

    assert!(
        matches!(error, DecisionError::Edit(EditError::NotApplied(_))),
        "{error:?}"
    );
    assert_eq!(fx.state_of(SOURCE_ID), None);
    assert!(fx.comms.ops().contains(&"restore source gen=2".to_owned()));
    let routed = fx
        .handle(Click::token(SOURCE_ID, 1, "approve", "q-ok"))
        .await;
    assert_eq!(routed.status(), "ok");
}

// py: test_growing_edit_publishes_new_buttons_last_on_a_recorded_chunk
#[tokio::test]
async fn growing_edit_publishes_new_buttons_last_on_a_recorded_chunk() {
    let fx = fixture();
    // The adapter sends a second chunk, then records both chunks before attaching buttons.
    fx.publisher.plan(|published| {
        if published.content == long_question() {
            Step::recording(&[SOURCE_MESSAGE, "300"])
        } else {
            Step::ok()
        }
    });
    fx.reissue().await;
    fx.comms.clear_ops();

    fx.edit(SOURCE_ID, &long_question(), Some(&ship()))
        .await
        .expect("edit");

    let ops = fx.comms.ops();
    assert!(position(&ops, "stage source gen=1") < position(&ops, "publish source gen=2"));
    assert!(position(&ops, "publish source gen=2") < position(&ops, "record source 99,300"));
    assert!(position(&ops, "record source 99,300") < position(&ops, "attach source gen=2"));
    assert_eq!(
        fx.comms.meta(SOURCE_ID)["platform_message_ids"],
        json!([SOURCE_MESSAGE, "300"])
    );
    let published = fx.publisher.last();
    assert_eq!(published.keyboard, Some(ship()));
    assert_eq!(published.generation, 2);

    // After a restart the button on the added chunk still finds its decision.
    let lost = fx.handle(Click::stale("q-lost").on_message("300")).await;
    assert_eq!(lost.status(), "reissued");
}

// py: test_failed_chunk_record_restores_the_untouched_decision
#[tokio::test]
async fn failed_chunk_record_restores_the_untouched_decision() {
    let fx = fixture();
    fx.publisher.plan(|published| {
        if published.content == long_question() {
            Step::recording(&[SOURCE_MESSAGE, "300"])
        } else {
            Step::ok()
        }
    });
    fx.reissue().await;
    fx.comms.fail_next_record();

    let error = fx
        .edit(SOURCE_ID, &long_question(), Some(&ship()))
        .await
        .expect_err("unrecorded chunk");

    let unavailable = StoreError::Direction.to_string();
    assert!(
        matches!(&error, DecisionError::Edit(EditError::NotApplied(text)) if *text == unavailable),
        "{error:?}"
    );
    // Only the button-less added chunk went out; the decision and its buttons are intact.
    let ops = fx.comms.ops();
    assert!(position(&ops, "record source 99,300") < position(&ops, "restore source gen=2"));
    let restored = fx.comms.row(SOURCE_ID);
    assert_eq!(restored.content, QUESTION);
    assert_eq!(stored_generation(&restored), 1);
    assert!(restored.metadata_json.get("platform_message_ids").is_none());
    let routed = fx
        .handle(Click::token(SOURCE_ID, 1, "approve", "q-ok"))
        .await;
    assert_eq!(routed.status(), "ok");
}

// py: test_partly_applied_edit_stays_staged_behind_recovery_buttons
#[tokio::test]
async fn partly_applied_edit_stays_staged_behind_recovery_buttons() {
    let fx = fixture();
    // Only the growing edit attaches buttons with a separate call, which Telegram refuses;
    // a later republish over the recorded chunks succeeds.
    let grown = AtomicBool::new(false);
    fx.publisher.plan(move |published| {
        if published.content == long_question() && !grown.swap(true, Ordering::SeqCst) {
            Step::recording(&[SOURCE_MESSAGE, "300"]).then(Err(EditError::Other(
                "editMessageReplyMarkup failed: Bad Request".to_owned(),
            )))
        } else {
            Step::ok()
        }
    });
    fx.reissue().await;

    let error = fx
        .edit(SOURCE_ID, &long_question(), Some(&ship()))
        .await
        .expect_err("refused buttons");

    assert!(
        matches!(&error, DecisionError::Edit(EditError::Other(text)) if text.contains("editMessageReplyMarkup failed")),
        "{error:?}"
    );
    // Telegram shows the new text, so the row is not rolled back to the old question.
    assert_eq!(fx.generation_of(SOURCE_ID), 2);
    assert_eq!(
        fx.comms.meta(SOURCE_ID)["platform_message_ids"],
        json!([SOURCE_MESSAGE, "300"])
    );
    assert!(!fx.comms.ops().iter().any(|op| op.starts_with("restore")));
    let old = fx
        .handle(Click::token(SOURCE_ID, 1, "approve", "q-old"))
        .await;
    assert_eq!(old.status(), "reissued");
    assert!(fx.comms.answers().is_empty());
    // The recovery buttons were never registered, so their click is a stale one.
    let recovery = fx.handle(Click::stale("q-recover")).await;
    assert_eq!(recovery.status(), "reissued");
}

// py: test_refused_shrinking_edit_keeps_the_buttons_on_the_last_chunk
#[tokio::test]
async fn refused_shrinking_edit_keeps_the_buttons_on_the_last_chunk() {
    let fx = fixture();
    fx.comms.insert(long_row());
    fx.publisher.plan(|_| {
        Step::fail(EditError::NotApplied(
            "editMessageText failed: Bad Request: message can't be edited".to_owned(),
        ))
    });

    let error = fx
        .edit(LONG_ID, "Short now?", Some(&ship()))
        .await
        .expect_err("refused edit");

    assert!(
        matches!(error, DecisionError::Edit(EditError::NotApplied(_))),
        "{error:?}"
    );
    let restored = fx.comms.row(LONG_ID);
    assert!(restored.content.starts_with("Review the plan below."));
    assert_eq!(
        restored.metadata_json["platform_message_ids"],
        json!(["200", "201"])
    );
    assert!(fx.comms.ops().contains(&"restore long gen=1".to_owned()));
}

// py: test_undeletable_surplus_chunk_stays_recorded
#[tokio::test]
async fn undeletable_surplus_chunk_stays_recorded() {
    let fx = fixture();
    fx.comms.insert(long_row());
    // The adapter could not delete chunk 201, so it records both chunks as still in use.
    fx.publisher.plan(|published| {
        if published.content == "Short now?" {
            Step::recording(&["200", "201"])
        } else {
            Step::ok()
        }
    });
    let yes = json!([[{"text": "Yes", "value": "yes"}]]);

    fx.edit(LONG_ID, "Short now?", Some(&yes))
        .await
        .expect("edit");

    assert_eq!(
        fx.comms.meta(LONG_ID)["platform_message_ids"],
        json!(["200", "201"])
    );
    // The old buttons left on chunk 201 still lead back to the decision after a restart.
    let handled = fx.handle(Click::stale("q-old").on_message("201")).await;
    assert_eq!(handled.status(), "reissued");
    let republished = fx.publisher.last();
    assert_eq!(republished.source, LONG_ID);
    assert_eq!(republished.keyboard, Some(yes));
    assert_eq!(republished.generation, 2);
}

// py: test_superseded_decision_is_refused_without_reissue
#[tokio::test]
async fn superseded_decision_is_refused_without_reissue() {
    let fx = fixture();
    assert!(
        fx.comms
            .stage_callback_edit(SOURCE_ID, 0, "Withdrawn", None)
            .await
            .expect("stage")
    );
    fx.comms.clear_ops();

    let handled = fx.handle(Click::stale("q-1")).await;

    assert_eq!(handled.status(), "superseded");
    assert!(fx.publisher.published().is_empty());
    assert!(fx.comms.ops().contains(&"get_message source".to_owned()));
}

// py: test_click_from_another_chat_is_not_reissued
#[tokio::test]
async fn click_from_another_chat_is_not_reissued() {
    let fx = fixture();

    let handled = fx.handle(Click::stale("q-1").in_chat(OTHER_CHAT)).await;

    assert!(!handled.routed);
    assert_eq!(handled.status(), "invalid");
    assert!(
        fx.comms
            .ops()
            .contains(&format!("lookup {SOURCE_MESSAGE}@{OTHER_CHAT}"))
    );
    assert!(fx.publisher.published().is_empty());
    assert_eq!(fx.state_of(SOURCE_ID), None);
}

// py: test_action_keyboard_is_not_reissued
#[tokio::test]
async fn action_keyboard_is_not_reissued() {
    let fx = fixture();
    fx.comms
        .set_meta(SOURCE_ID, "callback_action", json!(MENU_ACTION));

    let handled = fx.handle(Click::stale("q-1")).await;

    assert_eq!(handled.status(), "invalid");
    let ops = fx.comms.ops();
    assert!(ops.contains(&format!("lookup {SOURCE_MESSAGE}@{CHAT}")));
    assert!(!ops.iter().any(|op| op.starts_with("claim")));
    assert!(fx.publisher.published().is_empty());
}

// py: test_expired_known_token_outside_a_persisted_decision_resolves_invalid
#[tokio::test]
async fn expired_known_token_outside_a_persisted_decision_resolves_invalid() {
    // Python's three parameters: wrong_chat, action_keyboard, unpersisted_source.
    for (chat, platform_id, action) in [
        (OTHER_CHAT, SOURCE_MESSAGE, None),
        (CHAT, SOURCE_MESSAGE, Some(MENU_ACTION)),
        (CHAT, "555", None),
    ] {
        let fx = fixture();
        if let Some(action) = action {
            fx.comms
                .set_meta(SOURCE_ID, "callback_action", json!(action));
        }
        let click = Click::stale("q-1")
            .with("callback_status", json!("expired"))
            .in_chat(chat)
            .on_message(platform_id);

        let handled = fx.handle(click).await;

        assert!(!handled.routed, "{chat} {platform_id} {action:?}");
        assert_eq!(handled.status(), "invalid");
        assert!(
            fx.comms
                .ops()
                .contains(&format!("lookup {platform_id}@{chat}"))
        );
        assert!(fx.publisher.published().is_empty());
        assert_eq!(fx.state_of(SOURCE_ID), None);
        assert!(fx.comms.answers().is_empty());
    }
}

// py: test_expired_known_token_without_a_source_message_resolves_invalid
#[tokio::test]
async fn expired_known_token_without_a_source_message_resolves_invalid() {
    let fx = fixture();
    let click = Click::stale("q-1")
        .with("callback_status", json!("expired"))
        .without("callback_source_message_id");

    let handled = fx.handle(click).await;

    assert!(!handled.routed);
    assert_eq!(handled.status(), "invalid");
    assert!(!fx.comms.ops().iter().any(|op| op.starts_with("lookup")));
    assert!(fx.publisher.published().is_empty());
    assert!(fx.comms.answers().is_empty());
}

// py: test_decision_state_transitions_are_compare_and_set
/// Pins the compare-and-set contract [`DecisionStore`] documents, on the fake every other
/// test relies on; Python runs the same sequence against the SQL.
#[tokio::test]
async fn decision_state_transitions_are_compare_and_set() {
    let fx = fixture();
    let store = &fx.comms;
    let replacement = ship();

    // Two writers that both observed generation 0: one wins.
    assert!(
        store
            .claim_callback_reissue(SOURCE_ID, 0)
            .await
            .expect("claim")
    );
    assert!(
        !store
            .claim_callback_reissue(SOURCE_ID, 0)
            .await
            .expect("claim")
    );
    let stale = store
        .stage_callback_edit(SOURCE_ID, 0, "Ship it?", Some(&replacement))
        .await;
    assert!(!stale.expect("stage"));
    let staged = store
        .stage_callback_edit(SOURCE_ID, 1, "Ship it?", Some(&replacement))
        .await;
    assert!(staged.expect("stage"));
    assert_eq!(store.meta(SOURCE_ID)["inline_keyboard"], replacement);

    let old = Click::token(SOURCE_ID, 1, "ship", "q-old").build();
    let new = Click::token(SOURCE_ID, 2, "ship", "q-new").build();
    let again = Click::token(SOURCE_ID, 2, "ship", "q-again").build();
    let stale_answer = store.accept_callback_decision(SOURCE_ID, 1, &old).await;
    assert!(stale_answer.expect("accept").is_none());
    let answer = store.accept_callback_decision(SOURCE_ID, 2, &new).await;
    assert!(answer.expect("accept").is_some());
    let second_answer = store.accept_callback_decision(SOURCE_ID, 2, &again).await;
    assert!(second_answer.expect("accept").is_none());
    // New buttons never reopen an answered decision.
    let reopened = store
        .stage_callback_edit(SOURCE_ID, 2, "Ship again?", Some(&replacement))
        .await;
    assert!(!reopened.expect("stage"));
    assert_eq!(fx.state_of(SOURCE_ID).as_deref(), Some("answered"));
    // Removing the buttons of an answered decision keeps its answer.
    let removed = store
        .stage_callback_edit(SOURCE_ID, 2, "Shipped", None)
        .await;
    assert!(removed.expect("stage"));
    assert_eq!(fx.state_of(SOURCE_ID).as_deref(), Some("answered"));
    assert_eq!(store.answers().len(), 1);
}

// ---- answers owed to the asking session ----------------------------------------------------

// py: test_cli_asker_reads_its_answer_once_from_the_mailbox
#[tokio::test]
async fn cli_asker_reads_its_answer_once_from_the_mailbox() {
    // Python's wake-error parameter belongs to the mailbox wake, outside this module; the
    // answer this module returns is the same either way.
    let fx = fixture();
    fx.comms.set_comms_asker(false);
    fx.reissue().await;

    let handled = fx
        .handle(Click::token(SOURCE_ID, 1, "approve", "q-ok"))
        .await;

    let answer = handled.answer.expect("accepted answer");
    assert_eq!(answer.metadata_json["answer_delivery"], json!("mailbox"));
    assert_eq!(answer.answer_outcome(), None);
    // The mailbox reader consumes it: nothing reaches the responder or Telegram from here.
    assert!(fx.responder.handoffs().is_empty());
    assert_eq!(fx.publisher.published().len(), 1);
}

// py: test_comms_asker_gets_its_answer_as_one_turn_in_its_own_chat
#[tokio::test]
async fn comms_asker_gets_its_answer_as_one_turn_in_its_own_chat() {
    let fx = fixture();
    fx.reissue().await;

    let handled = fx
        .handle(Click::token(SOURCE_ID, 1, "approve", "q-ok"))
        .await;

    let answer = handled.answer.expect("accepted answer");
    assert_eq!(answer.metadata_json["answer_delivery"], json!("responder"));
    assert_eq!(answer.answer_outcome(), Some("pending"));
    assert_eq!(answer.answer_attempt(), 1);
    // The event fan-out, not this module, hands the answer to the responder once.
    assert!(fx.responder.handoffs().is_empty());
    // A first pending attempt looks like any answered decision: no status is shown.
    fx.show_status(answer.id).await.expect("status");
    assert_eq!(fx.publisher.published().len(), 1);
}

// py: test_failed_comms_answer_turn_is_recorded_and_never_replayed
#[tokio::test]
async fn failed_comms_answer_turn_is_recorded_and_never_replayed() {
    let fx = fixture();
    let answer_id = fx.answered_with("failed").await;

    // Recovery may show the status again; it never replays the turn.
    fx.show_status(answer_id).await.expect("status");
    fx.show_status(answer_id).await.expect("status");

    assert!(fx.responder.handoffs().is_empty());
    let failed = fx.comms.row(answer_id);
    assert_eq!(
        (failed.answer_outcome(), failed.answer_attempt()),
        (Some("failed"), 1)
    );
    assert!(!fx.comms.ops().iter().any(|op| op.starts_with("consume")));
}

// py: test_command_shaped_decision_value_is_answered_not_run
#[tokio::test]
async fn command_shaped_decision_value_is_answered_not_run() {
    let fx = fixture();
    fx.comms.set_meta(
        SOURCE_ID,
        "inline_keyboard",
        json!([[{"text": "Start over", "value": "/reset"}, {"text": "Changes", "value": "changes"}]]),
    );
    fx.reissue().await;

    let handled = fx
        .handle(Click::token(SOURCE_ID, 1, "/reset", "q-ok"))
        .await;

    assert_eq!(handled.answer.expect("accepted answer").content, "/reset");
    assert!(fx.comms.ops().contains(&"accept source gen=1".to_owned()));
    assert!(fx.responder.handoffs().is_empty());
}

// py: test_sender_revoked_before_the_click_leaves_the_decision_open
#[tokio::test]
async fn sender_revoked_before_the_click_leaves_the_decision_open() {
    // Access policy refuses the click before settlement, so the refused click never reaches
    // this module; its token was consumed by the registry all the same.
    let fx = fixture();
    fx.reissue().await;
    assert_eq!(fx.state_of(SOURCE_ID), None);

    // Once readmitted, the spent button reissues the still-open decision.
    let spent = fx.handle(Click::stale("q-spent")).await;
    assert_eq!(spent.status(), "reissued");
    assert_eq!(fx.publisher.last().generation, 2);
    let routed = fx
        .handle(Click::token(SOURCE_ID, 2, "approve", "q-ok"))
        .await;
    assert!(routed.routed);
    assert_eq!(fx.state_of(SOURCE_ID).as_deref(), Some("answered"));
}

// py: test_policy_revoked_after_the_click_blocks_the_answer_durably
#[tokio::test]
async fn policy_revoked_after_the_click_blocks_the_answer_durably() {
    // Python's two parameters revoke the policy two ways; the responder blocks the answer
    // either way, and this module shows the block the same way.
    let fx = fixture();
    let answer_id = fx.answered_with("blocked").await;

    fx.show_status(answer_id).await.expect("status");

    // The decision says why the answer went nowhere, once, and offers no retry.
    let statuses: Vec<Published> = fx
        .publisher
        .published()
        .into_iter()
        .filter(|published| published.content.contains("Answer \u{201c}"))
        .collect();
    let [status] = statuses.as_slice() else {
        panic!("one status edit: {statuses:?}");
    };
    assert!(status.content.contains("not delivered"));
    assert_eq!(status.keyboard, None);
    assert_eq!(status.generation, 2);
    assert_eq!(
        fx.comms.meta(answer_id)["answer_status_shown"],
        json!("1:blocked")
    );
    assert!(fx.responder.handoffs().is_empty());
}

// py: test_failed_answer_offers_one_retry_that_runs_once_more
#[tokio::test]
async fn failed_answer_offers_one_retry_that_runs_once_more() {
    let fx = fixture();
    let answer_id = fx.answered_with("failed").await;

    fx.show_status(answer_id).await.expect("status");

    let failed = fx.publisher.last();
    assert!(failed.content.starts_with(&format!("{QUESTION}\n\n")));
    // A failed turn may have acted, so the status never claims it had no effect.
    assert!(failed.content.contains("may have partly acted"));
    assert!(failed.content.contains("may repeat actions"));
    assert_eq!(failed.keyboard, Some(retry_keyboard("1")));
    assert_eq!(failed.generation, 2);
    assert_eq!(
        failed.source_metadata["callback_action"],
        json!(RETRY_ANSWER_ACTION)
    );
    // The stored decision itself carries no action.
    assert!(fx.comms.meta(SOURCE_ID).get("callback_action").is_none());
    assert_eq!(
        fx.comms.meta(answer_id)["answer_status_shown"],
        json!("1:failed")
    );
    let ops = fx.comms.ops();
    assert!(position(&ops, "advance source gen=1") < position(&ops, "publish source gen=2"));
    assert!(position(&ops, "publish source gen=2") < position(&ops, "shown 1:failed"));

    let clicked = fx.handle(retry_click(2, "q-retry")).await;

    assert!(!clicked.routed);
    assert_eq!(clicked.status(), "retrying");
    let handoffs = fx.responder.handoffs();
    let [handoff] = handoffs.as_slice() else {
        panic!("one retried attempt");
    };
    assert_eq!(handoff.message.id, answer_id);
    assert_eq!(handoff.message.content, "approve");
    assert_eq!(handoff.message.answer_outcome(), Some("pending"));
    assert_eq!(handoff.message.answer_attempt(), 2);
    // The next attempt is handed on after the decision lock is released.
    assert!(handoff.lock_free);
    let ops = fx.comms.ops();
    assert!(ops.contains(&format!("consume attempt=1 by={SENDER}")));
    assert!(position(&ops, "publish source gen=3") < position(&ops, "handle_message"));
    let retrying = fx.publisher.last();
    assert_eq!(
        retrying.content,
        format!("{QUESTION}\n\nRetrying answer \u{201c}approve\u{201d} (attempt 2).")
    );
    assert_eq!(retrying.keyboard, None);

    // The responder delivers the retried attempt.
    fx.comms
        .set_meta(answer_id, "answer_outcome", json!("delivered"));
    fx.show_status(answer_id).await.expect("status");
    assert!(
        fx.publisher
            .last()
            .content
            .contains("delivered on retry (attempt 2)")
    );
    assert_eq!(
        fx.comms.meta(answer_id)["answer_status_shown"],
        json!("2:delivered")
    );

    // The button is spent: a second click on it never starts another attempt.
    let again = fx.handle(retry_click(2, "q-retry-again")).await;
    assert_eq!(again.status(), "answered");
    assert_eq!(fx.responder.handoffs().len(), 1);
}

// py: test_repeated_retry_taps_start_one_attempt
#[tokio::test]
async fn repeated_retry_taps_start_one_attempt() {
    let fx = fixture();
    let answer_id = fx.answered_with("failed").await;
    fx.show_status(answer_id).await.expect("status");

    let mut statuses = Vec::new();
    for n in 0..3 {
        let handled = fx.handle(retry_click(2, &format!("q-retry-{n}"))).await;
        statuses.push(handled.status());
    }

    assert_eq!(statuses, ["retrying", "answered", "answered"]);
    assert_eq!(fx.responder.handoffs().len(), 1);
    assert_eq!(fx.comms.row(answer_id).answer_attempt(), 2);
}

// py: test_retry_click_from_a_revoked_sender_consumes_nothing
#[tokio::test]
async fn retry_click_from_a_revoked_sender_consumes_nothing() {
    // Access policy refuses the click before this module; what this module refuses itself
    // is a Retry press through a non-Telegram adapter, or one naming no attempt.
    let fx = fixture();
    let answer_id = fx.answered_with("failed").await;
    fx.show_status(answer_id).await.expect("status");
    fx.comms.clear_ops();

    let decision = json!(SOURCE_ID.to_string());
    let mut elsewhere = retry_click(2, "q-elsewhere")
        .with("callback_decision_id", decision.clone())
        .build();
    let accepted = accept_decision_callback(&fx.ctx, None, &mut elsewhere)
        .await
        .expect("accept");
    assert!(accepted.is_none());
    assert_eq!(status_of(&elsewhere, None), "invalid");
    let mut unnumbered = retry_click(2, "q-unnumbered")
        .with("callback_value", json!("one"))
        .with("callback_decision_id", decision)
        .build();
    assert!(fx.accept(&mut unnumbered).await.is_none());
    assert_eq!(status_of(&unnumbered, None), "invalid");

    let failed = fx.comms.row(answer_id);
    assert_eq!(
        (failed.answer_outcome(), failed.answer_attempt()),
        (Some("failed"), 1)
    );
    assert!(!fx.comms.ops().iter().any(|op| op.starts_with("consume")));
    assert!(fx.responder.handoffs().is_empty());
}

// py: test_retry_on_a_lapsed_button_reissues_it
#[tokio::test]
async fn retry_on_a_lapsed_button_reissues_it() {
    let fx = fixture();
    let answer_id = fx.answered_with("failed").await;
    fx.show_status(answer_id).await.expect("status");

    // A restarted daemon has no live callback tokens.
    let lapsed = fx.handle(Click::stale("q-lapsed")).await;

    assert_eq!(lapsed.status(), "reissued");
    let reissued = fx.publisher.last();
    assert_eq!(reissued.keyboard, Some(retry_keyboard("1")));
    assert_eq!(reissued.generation, 3);
    assert!(reissued.content.contains("may have partly acted"));
    let retried = fx.handle(retry_click(3, "q-reissued-retry")).await;
    assert_eq!(retried.status(), "retrying");
    let handoffs = fx.responder.handoffs();
    assert_eq!(handoffs.len(), 1);
    assert_eq!(handoffs[0].message.answer_attempt(), 2);
}

// py: test_turn_claimed_by_an_earlier_daemon_is_in_doubt_not_rerun
#[tokio::test]
async fn turn_claimed_by_an_earlier_daemon_is_in_doubt_not_rerun() {
    // The responder's sweep marks the answer in doubt; this module shows it and reruns it
    // only on a Retry answer press.
    let fx = fixture();
    let answer_id = fx.answered_with("in_doubt").await;

    fx.show_status(answer_id).await.expect("status");

    assert!(fx.responder.handoffs().is_empty());
    let status = fx.publisher.last();
    assert!(status.content.contains("interrupted"));
    assert_eq!(status.keyboard, Some(retry_keyboard("1")));
    let retried = fx.handle(retry_click(2, "q-retry")).await;
    assert_eq!(retried.status(), "retrying");
    let handoffs = fx.responder.handoffs();
    let [handoff] = handoffs.as_slice() else {
        panic!("one retried attempt");
    };
    assert_eq!(handoff.message.content, "approve");
}

// py: test_recovery_leaves_this_daemons_running_turn_alone
#[tokio::test]
async fn recovery_leaves_this_daemons_running_turn_alone() {
    // A running (started) attempt has no status to show: nothing is advanced or published.
    let fx = fixture();
    let answer_id = fx.answered_with("started").await;
    fx.comms.clear_ops();

    fx.show_status(answer_id).await.expect("status");

    assert_eq!(fx.publisher.published().len(), 1);
    assert!(!fx.comms.ops().iter().any(|op| op.starts_with("advance")));
    assert_eq!(fx.generation_of(SOURCE_ID), 1);
    assert!(
        fx.comms
            .meta(answer_id)
            .get("answer_status_shown")
            .is_none()
    );
    assert!(fx.responder.handoffs().is_empty());
}

// py: test_cancelled_answer_turn_is_shown_in_doubt
#[tokio::test]
async fn cancelled_answer_turn_is_shown_in_doubt() {
    // The responder records a cancelled turn as in doubt; this module shows it with a retry.
    let fx = fixture();
    let answer_id = fx.answered_with("in_doubt").await;

    fx.show_status(answer_id).await.expect("status");

    let status = fx.publisher.last();
    assert!(status.content.contains("interrupted"));
    assert_eq!(status.keyboard, Some(retry_keyboard("1")));
    assert_eq!(
        fx.comms.meta(answer_id)["answer_status_shown"],
        json!("1:in_doubt")
    );
}

// py: test_status_lost_to_telegram_is_retried_until_shown
#[tokio::test]
async fn status_lost_to_telegram_is_retried_until_shown() {
    // The responder retries an unshown status; this module must leave it unshown when the
    // publish fails, and refuse the older buttons at each attempt.
    let fx = fixture();
    let answer_id = fx.answered_with("failed").await;
    let failed_edits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&failed_edits);
    fx.publisher.plan(move |_| {
        if counter.load(Ordering::SeqCst) < 2 {
            counter.fetch_add(1, Ordering::SeqCst);
            Step::fail(EditError::Other("telegram unreachable".to_owned()))
        } else {
            Step::ok()
        }
    });

    for _ in 0..2 {
        let lost = fx.show_status(answer_id).await;
        assert!(
            matches!(lost, Err(DecisionError::Edit(EditError::Other(_)))),
            "{lost:?}"
        );
        assert!(
            fx.comms
                .meta(answer_id)
                .get("answer_status_shown")
                .is_none()
        );
    }
    fx.show_status(answer_id).await.expect("status");

    assert_eq!(failed_edits.load(Ordering::SeqCst), 2);
    assert_eq!(
        fx.comms.meta(answer_id)["answer_status_shown"],
        json!("1:failed")
    );
    let generations: Vec<u64> = fx
        .publisher
        .published()
        .iter()
        .skip(1)
        .map(|published| published.generation)
        .collect();
    assert_eq!(generations, [2, 3, 4]);
    assert_eq!(fx.publisher.last().keyboard, Some(retry_keyboard("1")));
    assert!(fx.responder.handoffs().is_empty());
}

// py: test_retry_reapplies_current_policy_and_blocks_without_a_button
#[tokio::test]
async fn retry_reapplies_current_policy_and_blocks_without_a_button() {
    // The responder re-applies current policy to the retried attempt and blocks it; this
    // module hands the attempt on and then shows the block without a button.
    let fx = fixture();
    let answer_id = fx.answered_with("failed").await;
    fx.show_status(answer_id).await.expect("status");

    let clicked = fx.handle(retry_click(2, "q-retry")).await;
    assert_eq!(clicked.status(), "retrying");
    assert_eq!(fx.responder.handoffs().len(), 1);
    fx.comms
        .set_meta(answer_id, "answer_outcome", json!("blocked"));
    fx.show_status(answer_id).await.expect("status");

    let blocked = fx.comms.row(answer_id);
    assert_eq!(
        (blocked.answer_outcome(), blocked.answer_attempt()),
        (Some("blocked"), 2)
    );
    let status = fx.publisher.last();
    assert!(status.content.contains("not delivered"));
    assert_eq!(status.keyboard, None);
    assert_eq!(
        fx.comms.meta(answer_id)["answer_status_shown"],
        json!("2:blocked")
    );
}

// py: test_retry_shaped_option_on_a_pending_decision_is_an_ordinary_answer
#[tokio::test]
async fn retry_shaped_option_on_a_pending_decision_is_an_ordinary_answer() {
    // A Retry answer button's value is its attempt number; only its trusted callback action,
    // never an option value, makes a click a retry. Python's two parameters.
    for retry_shaped in ["gobby:retry-answer:1", "1"] {
        let fx = fixture();
        fx.comms.set_meta(
            SOURCE_ID,
            "inline_keyboard",
            json!([[{"text": "Pick", "value": retry_shaped}, {"text": "Changes", "value": "changes"}]]),
        );
        fx.reissue().await;

        let handled = fx
            .handle(Click::token(SOURCE_ID, 1, retry_shaped, "q-ok"))
            .await;

        assert_eq!(
            handled.answer.expect("accepted answer").content,
            retry_shaped
        );
        assert_eq!(fx.state_of(SOURCE_ID).as_deref(), Some("answered"));
        let ops = fx.comms.ops();
        assert!(ops.contains(&"accept source gen=1".to_owned()));
        assert!(!ops.iter().any(|op| op.starts_with("consume")));
        assert!(fx.responder.handoffs().is_empty());
    }
}

// ---- Rust-only: pure helpers, accessors and locks --------------------------------------------

fn with_metadata(metadata: Value) -> CommsMessage {
    outbound(SOURCE_ID, SOURCE_MESSAGE, "approve", metadata)
}

#[test]
fn answer_accessors_follow_python_properties() {
    let cases = [
        (json!({}), None, 1, None),
        (json!({"answer_outcome": 5}), None, 1, None),
        (
            json!({"answer_outcome": "failed", "answer_attempt": true}),
            Some("failed"),
            1,
            Some("1:failed"),
        ),
        (
            json!({"answer_outcome": "failed", "answer_attempt": 2.0}),
            Some("failed"),
            1,
            Some("1:failed"),
        ),
        (
            json!({"answer_outcome": "in_doubt"}),
            Some("in_doubt"),
            1,
            Some("1:in_doubt"),
        ),
        (
            json!({"answer_outcome": "blocked", "answer_attempt": 2}),
            Some("blocked"),
            2,
            Some("2:blocked"),
        ),
        (
            json!({"answer_outcome": "pending", "answer_attempt": 1}),
            Some("pending"),
            1,
            None,
        ),
        (
            json!({"answer_outcome": "delivered", "answer_attempt": 1}),
            Some("delivered"),
            1,
            None,
        ),
        (
            json!({"answer_outcome": "started", "answer_attempt": 2}),
            Some("started"),
            2,
            None,
        ),
        (
            json!({"answer_outcome": "pending", "answer_attempt": 3}),
            Some("pending"),
            3,
            Some("3:pending"),
        ),
        (
            json!({"answer_outcome": "delivered", "answer_attempt": 2}),
            Some("delivered"),
            2,
            Some("2:delivered"),
        ),
    ];
    for (metadata, outcome, attempt, key) in cases {
        let message = with_metadata(metadata.clone());
        assert_eq!(message.answer_outcome(), outcome, "{metadata}");
        assert_eq!(message.answer_attempt(), attempt, "{metadata}");
        assert_eq!(message.answer_status_key().as_deref(), key, "{metadata}");
    }
}

#[test]
fn generation_reads_python_integers() {
    let cases = [
        (json!({}), 0),
        (json!({"callback_generation": 3}), 3),
        (json!({"callback_generation": true}), 1),
        (json!({"callback_generation": false}), 0),
        (json!({"callback_generation": "3"}), 0),
        (json!({"callback_generation": 2.0}), 0),
        (json!({"callback_generation": null}), 0),
    ];
    for (metadata, expected) in cases {
        assert_eq!(decisions::generation(&metadata), expected, "{metadata}");
    }
}

#[test]
fn is_decision_needs_an_owned_outbound_keyboard_without_an_action() {
    assert!(decisions::is_decision(&source_row()));
    let mut inbound = source_row();
    inbound.direction = Direction::Inbound;
    assert!(!decisions::is_decision(&inbound));
    let mut unowned = source_row();
    unowned.session_id = None;
    assert!(!decisions::is_decision(&unowned));
    for (key, value, expected) in [
        ("inline_keyboard", json!([]), false),
        ("inline_keyboard", Value::Null, false),
        ("callback_action", json!(MENU_ACTION), false),
        ("callback_action", json!(""), true),
        ("callback_action", Value::Null, true),
    ] {
        let mut source = source_row();
        source.metadata_json[key] = value.clone();
        assert_eq!(decisions::is_decision(&source), expected, "{key}={value}");
    }
}

#[test]
fn retried_attempt_reads_ascii_decimal_values() {
    let cases = [
        (json!("1"), Some(1)),
        (json!("12"), Some(12)),
        (json!(""), None),
        (json!("-1"), None),
        (json!("1.0"), None),
        (json!(" 1"), None),
        (json!(1), None),
    ];
    for (value, expected) in cases {
        let click = with_metadata(json!({"callback_value": value}));
        assert_eq!(decisions::retried_attempt(&click), expected, "{value}");
    }
    assert_eq!(decisions::retried_attempt(&with_metadata(json!({}))), None);
}

#[test]
fn status_text_names_each_outcome() {
    let rerun = "Retry answer runs it once more and may repeat actions that already happened.";
    let cases = [
        (
            "failed",
            1,
            format!(
                "Answer “approve” was recorded, but its turn failed and may have partly acted. {rerun}"
            ),
        ),
        (
            "in_doubt",
            1,
            format!(
                "Answer “approve” was recorded, but its turn was interrupted before it finished and may have partly acted. {rerun}"
            ),
        ),
        (
            "blocked",
            1,
            "Answer “approve” was recorded but not delivered: this chat's access changed."
                .to_owned(),
        ),
        (
            "pending",
            2,
            "Retrying answer “approve” (attempt 2).".to_owned(),
        ),
        (
            "delivered",
            2,
            "Answer “approve” delivered on retry (attempt 2).".to_owned(),
        ),
    ];
    for (outcome, attempt, expected) in cases {
        let answer = with_metadata(json!({"answer_outcome": outcome, "answer_attempt": attempt}));
        assert_eq!(decisions::status_text(&answer), expected, "{outcome}");
    }
}

#[test]
fn decision_locks_share_one_lock_per_live_decision() {
    let locks = DecisionLocks::new();
    let first = locks.for_decision(SOURCE_ID);
    let again = locks.for_decision(SOURCE_ID);
    assert!(Arc::ptr_eq(&first, &again));
    assert!(!Arc::ptr_eq(&first, &locks.for_decision(OTHER_ID)));
    let guard = first.try_lock().expect("free lock");
    assert!(again.try_lock().is_err());
    drop(guard);
    assert!(again.try_lock().is_ok());
}

#[test]
fn decision_locks_keep_no_lock_without_a_holder() {
    let locks = DecisionLocks::new();
    let held = locks.for_decision(SOURCE_ID);
    let released = Arc::downgrade(&held);
    drop(held);
    let _other = locks.for_decision(OTHER_ID);
    assert!(released.upgrade().is_none());
}

/// Settles `click` with `telegram` and returns the routing bool and the click afterwards.
async fn settle_with(
    fx: &Fixture,
    telegram: Option<&dyn DecisionPublisher>,
    click: Click,
) -> (bool, CommsMessage) {
    let mut message = click.build();
    let routed = settle_decision_callback(&fx.ctx, &fx.channel, telegram, &mut message)
        .await
        .expect("settle");
    (routed, message)
}

/// Asserts that settlement only classified the click: it made no store or ledger call at all
/// (no lookup, read or write), left the click's metadata as built, and published nothing.
fn assert_untouched(fx: &Fixture, before: &Value, after: &CommsMessage) {
    let ops = fx.comms.ops();
    assert!(ops.is_empty(), "settle touched stored state: {ops:?}");
    assert_eq!(&after.metadata_json, before);
    assert!(after.metadata_json.get("callback_decision_id").is_none());
    assert!(fx.publisher.published().is_empty());
}

// Rust witness for telegram_decisions.py:171-172: a click with no usable chat_id
// returns `status == "ok"` and does nothing else (static gobby#23407 vector a).
#[tokio::test]
async fn click_without_a_chat_id_only_reports_whether_it_is_ok() {
    let chats: [Option<&str>; 2] = [None, Some("")];
    for chat in chats {
        for (click, expected) in [
            (Click::token(SOURCE_ID, 0, "approve", "q-ok"), true),
            (Click::stale("q-stale"), false),
        ] {
            let fx = fixture();
            let click = match chat {
                None => click.without("chat_id"),
                Some(chat) => click.in_chat(chat),
            };
            let before = click.clone_metadata();
            let (routed, after) = settle_with(&fx, Some(fx.telegram()), click).await;
            assert_eq!(routed, expected, "chat {chat:?}");
            assert_untouched(&fx, &before, &after);
        }
    }
}

// Rust witness for telegram_decisions.py:171-172, sibling branch: without a Telegram
// adapter a click only reports whether it is ok (static gobby#23407 vector b).
#[tokio::test]
async fn click_without_telegram_only_reports_whether_it_is_ok() {
    for (click, expected) in [
        (Click::token(SOURCE_ID, 0, "approve", "q-ok"), true),
        (Click::stale("q-stale"), false),
    ] {
        let fx = fixture();
        let before = click.clone_metadata();
        let (routed, after) = settle_with(&fx, None, click).await;
        assert_eq!(routed, expected);
        assert_untouched(&fx, &before, &after);
    }
}

// Rust witness for telegram_decisions.py:265-267: an answer with no chat_id publishes no
// status, advances no generation and marks nothing shown (static gobby#23407 vector c).
#[tokio::test]
async fn answer_without_a_chat_id_shows_no_status() {
    // The stored answer's chat_id is absent, or present and empty.
    for absent in [true, false] {
        let fx = fixture();
        let answer_id = fx.answered_with("failed").await;
        if absent {
            fx.comms.remove_meta(answer_id, "chat_id");
        } else {
            fx.comms.set_meta(answer_id, "chat_id", json!(""));
        }
        let published = fx.publisher.published().len();
        let generation = fx.generation_of(SOURCE_ID);
        fx.comms.clear_ops();

        fx.show_status(answer_id).await.expect("status");

        assert_eq!(fx.publisher.published().len(), published, "absent {absent}");
        assert_eq!(fx.generation_of(SOURCE_ID), generation, "absent {absent}");
        assert!(
            fx.comms
                .meta(answer_id)
                .get("answer_status_shown")
                .is_none(),
            "absent {absent}"
        );
        let ops = fx.comms.ops();
        assert!(
            !ops.iter()
                .any(|op| op.starts_with("advance") || op.starts_with("shown")),
            "status advanced or marked (absent {absent}): {ops:?}"
        );
    }
}
