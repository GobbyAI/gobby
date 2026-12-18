//! Question buttons answer a pending interaction without taking over terminal input. Each
//! test is the counterpart of the same-named case in
//! `tests/communications/test_telegram_questions.py`. `fixtures/telegram_questions.json` holds
//! what Python's `_render` produced for each prompt state, with interaction id
//! `00000000-0000-4000-8000-000000000001`, plus the resolution and feedback texts.
//!
//! The pending interaction store and the communications manager are fakes: Python's rows in
//! `pending_interactions` and its lifecycle waits are read here from the fake store's state.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_comms::adapter::AdapterError;
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::store::StoreError;
use gobby_comms::telegram_questions::{
    InteractionResult, NewInteraction, PendingInteractions, QUESTION_ACTION,
    QUESTION_TIMEOUT_SECONDS, QuestionComms, QuestionError, TelegramQuestionController,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

const SESSION_ID: Uuid = Uuid::from_u128(0x22222222_2222_4222_8222_222222222221);
const OTHER_SESSION_ID: Uuid = Uuid::from_u128(0x33333333_3333_4333_8333_333333333331);
const CHANNEL_ID: Uuid = Uuid::from_u128(0x44444444_4444_4444_8444_444444444441);
const CHANNEL: &str = "telegram";

type AskResult = Result<Option<Value>, QuestionError>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/telegram_questions.json")).expect("fixture JSON")
}

fn text(value: &Value) -> String {
    value.as_str().expect("fixture string").to_owned()
}

fn feedback(name: &str) -> String {
    text(&fixture()["feedback"][name])
}

fn resolution(name: &str) -> String {
    text(&fixture()["resolutions"][name])
}

fn render(name: &str) -> (String, Value) {
    let rendered = &fixture()["renders"][name];
    (text(&rendered["content"]), rendered["keyboard"].clone())
}

fn interaction_id() -> Uuid {
    Uuid::parse_str(fixture()["interaction_id"].as_str().expect("id")).expect("uuid")
}

fn tool_input() -> Value {
    fixture()["tool_input"].clone()
}

fn first_question() -> Value {
    tool_input()["questions"][0].clone()
}

fn second_question() -> Value {
    fixture()["second_question"].clone()
}

fn multi_select_input() -> Value {
    let mut question = first_question();
    question["multiSelect"] = json!(true);
    json!({"questions": [question]})
}

fn two_question_input() -> Value {
    json!({"questions": [first_question(), second_question()]})
}

/// A keyboard with each button's value parsed, so Python's `json.dumps` spacing
/// (`["id", 0, 0]`) and a compact native spelling compare equal.
fn parsed_keyboard(keyboard: &Value) -> Value {
    let rows = keyboard.as_array().expect("keyboard rows");
    Value::Array(
        rows.iter()
            .map(|row| {
                let buttons = row.as_array().expect("keyboard row");
                Value::Array(
                    buttons
                        .iter()
                        .map(|button| {
                            let value = button["value"].as_str().expect("button value");
                            json!({
                                "text": button["text"],
                                "value": serde_json::from_str::<Value>(value).expect("JSON value"),
                            })
                        })
                        .collect(),
                )
            })
            .collect(),
    )
}

fn created_at() -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000, 0).expect("timestamp")
}

fn telegram_channel() -> ChannelConfig {
    ChannelConfig {
        id: CHANNEL_ID,
        channel_type: "telegram".to_owned(),
        name: CHANNEL.to_owned(),
        enabled: true,
        config_json: Map::new(),
        webhook_secret: None,
    }
}

fn inbound(content: &str, content_type: &str, metadata: Value) -> CommsMessage {
    CommsMessage {
        id: Uuid::from_u128(0x55555555_5555_4555_8555_555555555551),
        channel_id: CHANNEL_ID,
        direction: Direction::Inbound,
        content: content.to_owned(),
        created_at: created_at(),
        identity_id: None,
        content_type: content_type.to_owned(),
        platform_message_id: None,
        platform_thread_id: None,
        session_id: Some(SESSION_ID),
        status: "received".to_owned(),
        error: None,
        metadata_json: metadata,
    }
}

fn typed(content: &str, metadata: Value) -> CommsMessage {
    inbound(content, "text", metadata)
}

/// A verified callback press, its value spelled as Python's `json.dumps` writes it.
fn callback(option: Value, question: u64) -> CommsMessage {
    let option = serde_json::to_string(&option).expect("option JSON");
    inbound(
        "answer",
        "callback",
        json!({
            "callback_status": "ok",
            "callback_action": QUESTION_ACTION,
            "callback_value": format!("[\"{}\", {question}, {option}]", interaction_id()),
            "chat_id": "42",
        }),
    )
}

fn answers(output: &Value) -> &Value {
    &output["hookSpecificOutput"]["decision"]["updatedInput"]["answers"]
}

/// Lets every ready task run without moving the paused clock.
async fn settle() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

/// Waits for `ready` within one second of paused time, far inside the question window.
async fn eventually(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while !ready() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---- pending interactions ----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct Created {
    session_id: Uuid,
    kind: String,
    provider: String,
    payload: Value,
    tool_name: String,
    timeout_seconds: u64,
}

struct Interaction {
    id: Uuid,
    session_id: Uuid,
    timeout_seconds: u64,
    status: &'static str,
    response: Option<Value>,
    waiter: Option<oneshot::Sender<InteractionResult>>,
    receiver: Option<oneshot::Receiver<InteractionResult>>,
}

#[derive(Default)]
struct PendingState {
    interactions: Vec<Interaction>,
    created: Vec<Created>,
    resolves: Vec<(Uuid, String, Value)>,
    /// Python's turn-lifecycle waits: entered on create, cleared on resolve or expiry.
    lifecycle_waits: usize,
}

/// Python's `PendingInteractionManager` in memory. Ids start at the fixture's interaction id.
#[derive(Default)]
struct FakePending {
    state: Mutex<PendingState>,
}

impl FakePending {
    fn status(&self, id: Uuid) -> Option<&'static str> {
        let state = lock(&self.state);
        state
            .interactions
            .iter()
            .find(|i| i.id == id)
            .map(|i| i.status)
    }

    fn session_statuses(&self, session_id: Uuid) -> Vec<&'static str> {
        let state = lock(&self.state);
        state
            .interactions
            .iter()
            .filter(|i| i.session_id == session_id)
            .map(|i| i.status)
            .collect()
    }

    fn response(&self, id: Uuid) -> Option<Value> {
        let state = lock(&self.state);
        state
            .interactions
            .iter()
            .find(|i| i.id == id)
            .and_then(|i| i.response.clone())
    }

    fn created(&self) -> Vec<Created> {
        lock(&self.state).created.clone()
    }

    fn resolves(&self) -> Vec<(Uuid, String, Value)> {
        lock(&self.state).resolves.clone()
    }

    fn lifecycle_waits(&self) -> usize {
        lock(&self.state).lifecycle_waits
    }

    fn finish(&self, id: Uuid, status: &'static str, result: InteractionResult) -> bool {
        let mut state = lock(&self.state);
        let Some(interaction) = state.interactions.iter_mut().find(|i| i.id == id) else {
            return false;
        };
        if interaction.status != "pending" {
            return false;
        }
        interaction.status = status;
        interaction.response.clone_from(&result.response);
        if let Some(waiter) = interaction.waiter.take() {
            let _ = waiter.send(result);
        }
        state.lifecycle_waits -= 1;
        true
    }

    fn expire_now(&self, id: Uuid) {
        let timeout = InteractionResult {
            decision: "timeout".to_owned(),
            response: None,
        };
        self.finish(id, "expired", timeout);
    }
}

impl PendingInteractions for FakePending {
    fn create<'a>(
        &'a self,
        request: NewInteraction<'a>,
    ) -> BoxFut<'a, Result<Uuid, QuestionError>> {
        Box::pin(async move {
            let mut state = lock(&self.state);
            let offset = u128::try_from(state.interactions.len()).expect("count");
            let id = Uuid::from_u128(interaction_id().as_u128() + offset);
            let (waiter, receiver) = oneshot::channel();
            state.interactions.push(Interaction {
                id,
                session_id: request.session_id,
                timeout_seconds: request.timeout_seconds,
                status: "pending",
                response: None,
                waiter: Some(waiter),
                receiver: Some(receiver),
            });
            state.created.push(Created {
                session_id: request.session_id,
                kind: request.kind.to_owned(),
                provider: request.provider.to_owned(),
                payload: request.payload.clone(),
                tool_name: request.tool_name.to_owned(),
                timeout_seconds: request.timeout_seconds,
            });
            state.lifecycle_waits += 1;
            Ok(id)
        })
    }

    fn wait(&self, interaction_id: Uuid) -> BoxFut<'_, InteractionResult> {
        Box::pin(async move {
            let taken = {
                let mut state = lock(&self.state);
                state
                    .interactions
                    .iter_mut()
                    .find(|i| i.id == interaction_id)
                    .and_then(|i| Some((i.receiver.take()?, i.timeout_seconds)))
            };
            let Some((receiver, timeout_seconds)) = taken else {
                return InteractionResult {
                    decision: "deny".to_owned(),
                    response: Some(json!({"reason": "unknown_interaction"})),
                };
            };
            let window = Duration::from_secs(timeout_seconds);
            match tokio::time::timeout(window, receiver).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) | Err(_) => {
                    self.expire_now(interaction_id);
                    InteractionResult {
                        decision: "timeout".to_owned(),
                        response: None,
                    }
                }
            }
        })
    }

    fn resolve<'a>(
        &'a self,
        interaction_id: Uuid,
        decision: &'a str,
        response: Value,
    ) -> BoxFut<'a, Result<bool, QuestionError>> {
        Box::pin(async move {
            lock(&self.state).resolves.push((
                interaction_id,
                decision.to_owned(),
                response.clone(),
            ));
            let result = InteractionResult {
                decision: decision.to_owned(),
                response: Some(response),
            };
            Ok(self.finish(interaction_id, "resolved", result))
        })
    }

    fn expire(&self, interaction_id: Uuid) -> BoxFut<'_, Result<(), QuestionError>> {
        Box::pin(async move {
            self.expire_now(interaction_id);
            Ok(())
        })
    }
}

// ---- communications manager ---------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct Edit {
    channel_name: String,
    message_id: Uuid,
    content: String,
    conversation_id: String,
    inline_keyboard: Option<Value>,
}

struct CommsState {
    channels: Vec<ChannelConfig>,
    attached_destination: Option<String>,
    attached_session: Option<Uuid>,
    stored_reply_source: Option<CommsMessage>,
    send_failure: Option<String>,
    sent: Vec<CommsMessage>,
    edits: Vec<Edit>,
    destination_lookups: Vec<(Uuid, Uuid)>,
    session_lookups: Vec<(Uuid, String)>,
    reply_lookups: Vec<(String, String, String)>,
}

/// The manager calls the controller makes, recorded. A send appends a stored outbound
/// message whose metadata is what the controller passed, as Python's harness does.
struct FakeComms {
    state: Mutex<CommsState>,
    sends: watch::Sender<usize>,
}

impl FakeComms {
    fn new() -> Self {
        Self {
            state: Mutex::new(CommsState {
                channels: vec![telegram_channel()],
                attached_destination: Some("dm:42".to_owned()),
                attached_session: Some(SESSION_ID),
                stored_reply_source: None,
                send_failure: None,
                sent: Vec::new(),
                edits: Vec::new(),
                destination_lookups: Vec::new(),
                session_lookups: Vec::new(),
                reply_lookups: Vec::new(),
            }),
            sends: watch::channel(0).0,
        }
    }

    fn state(&self) -> MutexGuard<'_, CommsState> {
        lock(&self.state)
    }

    fn sent(&self) -> Vec<CommsMessage> {
        self.state().sent.clone()
    }

    fn last_sent(&self) -> CommsMessage {
        self.state().sent.last().cloned().expect("a sent message")
    }

    fn edits(&self) -> Vec<Edit> {
        self.state().edits.clone()
    }

    fn last_edit(&self) -> Edit {
        self.state().edits.last().cloned().expect("a keyboard edit")
    }
}

impl QuestionComms for FakeComms {
    fn list_channels(&self) -> BoxFut<'_, Result<Vec<ChannelConfig>, StoreError>> {
        Box::pin(async move { Ok(self.state().channels.clone()) })
    }

    fn channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        Box::pin(async move {
            Ok(self
                .state()
                .channels
                .iter()
                .find(|c| c.name == name)
                .cloned())
        })
    }

    fn attached_destination(
        &self,
        channel_id: Uuid,
        session_id: Uuid,
    ) -> BoxFut<'_, Result<Option<String>, StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state.destination_lookups.push((channel_id, session_id));
            Ok(state.attached_destination.clone())
        })
    }

    fn attached_session<'a>(
        &'a self,
        channel_id: Uuid,
        destination: &'a str,
    ) -> BoxFut<'a, Result<Option<Uuid>, StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state
                .session_lookups
                .push((channel_id, destination.to_owned()));
            Ok(state.attached_session)
        })
    }

    fn message_by_platform_id<'a>(
        &'a self,
        channel_name: &'a str,
        platform_message_id: &'a str,
        platform_destination: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state.reply_lookups.push((
                channel_name.to_owned(),
                platform_message_id.to_owned(),
                platform_destination.to_owned(),
            ));
            Ok(state.stored_reply_source.clone())
        })
    }

    fn send_message<'a>(
        &'a self,
        channel_name: &'a str,
        content: &'a str,
        session_id: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<CommsMessage, AdapterError>> {
        Box::pin(async move {
            let count = {
                let mut state = self.state();
                if let Some(failure) = &state.send_failure {
                    return Err(AdapterError::Transient(failure.clone()));
                }
                let index = u128::try_from(state.sent.len()).expect("count");
                let channel_id = state
                    .channels
                    .iter()
                    .find(|c| c.name == channel_name)
                    .map_or(Uuid::nil(), |c| c.id);
                state.sent.push(CommsMessage {
                    id: Uuid::from_u128(0x66666666_6666_4666_8666_000000000000 + index),
                    channel_id,
                    direction: Direction::Outbound,
                    content: content.to_owned(),
                    created_at: created_at(),
                    identity_id: None,
                    content_type: "text".to_owned(),
                    platform_message_id: Some(format!("platform-{index}")),
                    platform_thread_id: None,
                    session_id,
                    status: "sent".to_owned(),
                    error: None,
                    metadata_json: Value::Object(metadata),
                });
                state.sent.len()
            };
            self.sends.send_replace(count);
            Ok(self.last_sent())
        })
    }

    fn edit_keyboard_message<'a>(
        &'a self,
        channel_name: &'a str,
        message_id: Uuid,
        content: &'a str,
        conversation_id: &'a str,
        inline_keyboard: Option<Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            self.state().edits.push(Edit {
                channel_name: channel_name.to_owned(),
                message_id,
                content: content.to_owned(),
                conversation_id: conversation_id.to_owned(),
                inline_keyboard,
            });
            Ok(())
        })
    }
}

// ---- harness ------------------------------------------------------------------------------

struct Harness {
    controller: Arc<TelegramQuestionController>,
    pending: Arc<FakePending>,
    comms: Arc<FakeComms>,
}

impl Harness {
    fn new() -> Self {
        let comms = Arc::new(FakeComms::new());
        let controller = Arc::new(TelegramQuestionController::new(comms.clone()));
        Self {
            controller,
            pending: Arc::new(FakePending::default()),
            comms,
        }
    }

    async fn ask(&self, tool_call_id: &str, tool_input: &Value) -> AskResult {
        self.controller
            .ask(self.pending.clone(), SESSION_ID, tool_call_id, tool_input)
            .await
    }

    /// Spawns `ask` and returns once its prompt is sent. Readiness is event-driven: an `ask`
    /// that ends before sending fails here with its result instead of hanging.
    async fn start(&self, tool_input: Value) -> JoinHandle<AskResult> {
        let controller = self.controller.clone();
        let pending: Arc<dyn PendingInteractions> = self.pending.clone();
        let mut sends = self.comms.sends.subscribe();
        let before = *sends.borrow_and_update();
        let mut task =
            tokio::spawn(async move { controller.ask(pending, SESSION_ID, "", &tool_input).await });
        loop {
            tokio::select! {
                ended = &mut task => {
                    panic!("Question ended before sending its prompt: {ended:?}");
                }
                changed = sends.changed() => {
                    changed.expect("send watch open");
                    if *sends.borrow_and_update() > before {
                        return task;
                    }
                }
            }
        }
    }

    async fn handle(&self, message: &CommsMessage) -> bool {
        match self.controller.handle(CHANNEL, message).await {
            Ok(consumed) => consumed,
            Err(error) => panic!("handle failed: {error:?}"),
        }
    }

    async fn terminal_answer(&self, tool_call_id: &str, tool_input: &Value) {
        let answered = self
            .controller
            .terminal_answer(SESSION_ID, tool_call_id, tool_input)
            .await;
        assert!(answered.is_ok(), "terminal_answer failed: {answered:?}");
    }

    fn prompt(&self) -> CommsMessage {
        self.comms
            .sent()
            .first()
            .cloned()
            .expect("the question prompt")
    }

    fn terminal_resolve(&self) -> (Uuid, String, Value) {
        (
            interaction_id(),
            "answer".to_owned(),
            json!({"source": "terminal"}),
        )
    }
}

async fn finished(task: JoinHandle<AskResult>) -> Option<Value> {
    match task.await.expect("ask task joined") {
        Ok(output) => output,
        Err(error) => panic!("ask failed: {error:?}"),
    }
}

async fn answered(task: JoinHandle<AskResult>) -> Value {
    finished(task).await.expect("a Telegram answer")
}

fn assert_feedback(message: &CommsMessage, expected: &str) {
    assert_eq!(message.content, expected);
    assert_eq!(
        message.session_id, None,
        "feedback must not speak for the session"
    );
    assert_eq!(message.metadata_json, json!({"platform_destination": "42"}));
}

// ---- cases --------------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn test_attached_question_sends_options_and_callback_answers() {
    let harness = Harness::new();
    let task = harness.start(tool_input()).await;

    assert_eq!(
        harness.pending.created(),
        vec![Created {
            session_id: SESSION_ID,
            kind: "ask_user".to_owned(),
            provider: "claude".to_owned(),
            payload: tool_input(),
            tool_name: "AskUserQuestion".to_owned(),
            timeout_seconds: 110,
        }]
    );
    assert_eq!(QUESTION_TIMEOUT_SECONDS, 110);
    assert_eq!(
        fixture()["question_timeout_seconds"],
        json!(QUESTION_TIMEOUT_SECONDS)
    );
    assert_eq!(fixture()["question_action"], json!(QUESTION_ACTION));
    assert_eq!(
        harness.comms.state().destination_lookups,
        vec![(CHANNEL_ID, SESSION_ID)]
    );

    let sent = harness.comms.sent();
    assert_eq!(sent.len(), 1);
    let prompt = &sent[0];
    let (content, keyboard) = render("single");
    assert_eq!(prompt.content, content);
    assert_eq!(prompt.session_id, Some(SESSION_ID));
    let metadata = prompt.metadata_json.as_object().expect("metadata");
    let mut keys: Vec<&str> = metadata.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "callback_action",
            "callback_ttl_seconds",
            "inline_keyboard",
            "pending_question_id",
            "platform_destination",
        ]
    );
    assert_eq!(metadata["platform_destination"], json!("42"));
    assert_eq!(metadata["callback_action"], json!(QUESTION_ACTION));
    assert_eq!(metadata["callback_ttl_seconds"], json!(110));
    assert_eq!(
        metadata["pending_question_id"],
        json!(interaction_id().to_string())
    );
    assert_eq!(
        parsed_keyboard(&metadata["inline_keyboard"]),
        parsed_keyboard(&keyboard)
    );
    let texts: Vec<&Value> = metadata["inline_keyboard"][0]
        .as_array()
        .expect("row")
        .iter()
        .map(|b| &b["text"])
        .collect();
    assert_eq!(texts, [&json!("React"), &json!("Vue"), &json!("Other")]);

    assert!(harness.handle(&callback(json!(0), 0)).await);
    let output = finished(task).await.expect("a Telegram answer");
    let mut updated = tool_input();
    updated["answers"] = json!({"Which framework?": "React"});
    assert_eq!(
        output,
        json!({
            "hookSpecificOutput": {
                "hookEventName": "PermissionRequest",
                "decision": {"behavior": "allow", "updatedInput": updated},
            }
        })
    );
    assert_feedback(&harness.comms.sent()[1], &feedback("answered"));
    // The retiring edit re-renders after the answer is recorded.
    let (answered_content, _) = render("single_answered");
    assert_eq!(
        harness.comms.last_edit(),
        Edit {
            channel_name: CHANNEL.to_owned(),
            message_id: prompt.id,
            content: format!("{answered_content}\n{}", resolution("telegram")),
            conversation_id: "42".to_owned(),
            inline_keyboard: None,
        }
    );

    assert!(harness.handle(&callback(json!(1), 0)).await);
    assert_feedback(&harness.comms.last_sent(), &feedback("already_resolved"));
    let sent_count = harness.comms.sent().len();
    let resolves = harness.pending.resolves();
    harness
        .terminal_answer("native-tool-id", &tool_input())
        .await;
    assert_eq!(
        harness.pending.resolves(),
        resolves,
        "terminal must not resolve again"
    );
    assert_eq!(harness.controller.open_prompts(), 0);
    assert_eq!(harness.comms.sent().len(), sent_count);
    assert_eq!(harness.pending.status(interaction_id()), Some("resolved"));
    let response = harness
        .pending
        .response(interaction_id())
        .expect("response");
    assert_eq!(response["source"], json!("telegram"));
}

#[tokio::test(start_paused = true)]
async fn test_topic_feedback_preserves_thread_without_impersonating_target() {
    let harness = Harness::new();
    harness.comms.state().attached_destination = Some("topic:42:117".to_owned());
    let task = harness.start(tool_input()).await;
    let metadata = harness.prompt().metadata_json;
    assert_eq!(metadata["thread_id"], json!("117"));
    assert_eq!(metadata["platform_destination"], json!("42"));

    let mut press = callback(json!(0), 0);
    press.metadata_json["message_thread_id"] = json!("117");
    assert!(harness.handle(&press).await);
    answered(task).await;
    assert!(harness.handle(&press).await);
    let feedback_message = harness.comms.last_sent();
    assert_eq!(feedback_message.content, feedback("already_resolved"));
    assert_eq!(feedback_message.session_id, None);
    assert_eq!(
        feedback_message.metadata_json,
        json!({"platform_destination": "42", "thread_id": "117"})
    );
}

#[tokio::test(start_paused = true)]
async fn test_terminal_answer_wins_and_second_tap_is_resolved() {
    let harness = Harness::new();
    let task = harness.start(tool_input()).await;
    harness
        .terminal_answer("native-tool-id", &tool_input())
        .await;
    assert_eq!(harness.pending.resolves(), vec![harness.terminal_resolve()]);
    assert_eq!(finished(task).await, None);

    let (content, _) = render("single");
    let edit = harness.comms.last_edit();
    assert_eq!(
        edit.content,
        format!("{content}\n{}", resolution("terminal"))
    );
    assert_eq!(edit.inline_keyboard, None);

    assert!(harness.handle(&callback(json!(0), 0)).await);
    assert_feedback(&harness.comms.last_sent(), &feedback("already_resolved"));
}

#[tokio::test(start_paused = true)]
async fn test_unattached_question_sends_nothing() {
    let harness = Harness::new();
    harness.comms.state().attached_destination = None;
    let result = harness.ask("", &tool_input()).await;
    assert!(
        matches!(result, Ok(None)),
        "expected no Telegram question, got {result:?}"
    );
    assert!(harness.comms.sent().is_empty());
    assert!(
        harness.pending.created().is_empty(),
        "no pending interaction without a channel"
    );
}

#[tokio::test(start_paused = true)]
async fn test_reply_requires_other_tap() {
    for question_count in [1, 2] {
        let harness = Harness::new();
        let input = if question_count == 2 {
            let mut second = first_question();
            second["question"] = json!("Which language?");
            json!({"questions": [first_question(), second]})
        } else {
            tool_input()
        };
        let task = harness.start(input.clone()).await;
        harness.comms.state().stored_reply_source = Some(harness.prompt());
        let reply = typed(
            "Svelte",
            json!({"chat_id": "42", "reply_to_message_id": "prompt"}),
        );
        assert!(harness.handle(&reply).await, "{question_count} questions");
        assert_eq!(
            harness.comms.state().reply_lookups,
            vec![(CHANNEL.to_owned(), "prompt".to_owned(), "42".to_owned())]
        );
        assert_feedback(&harness.comms.last_sent(), &feedback("choose_other"));
        settle().await;
        assert!(!task.is_finished(), "{question_count} questions");
        harness.terminal_answer("native-tool-id", &input).await;
        assert_eq!(harness.pending.resolves(), vec![harness.terminal_resolve()]);
        assert_eq!(finished(task).await, None, "{question_count} questions");
    }
}

#[tokio::test(start_paused = true)]
async fn test_other_typed_answer_is_consumed() {
    let harness = Harness::new();
    let task = harness.start(tool_input()).await;
    assert!(harness.handle(&callback(json!("other"), 0)).await);
    assert_feedback(&harness.comms.last_sent(), &feedback("reply_with_answer"));

    assert!(
        harness
            .handle(&typed("Svelte", json!({"chat_id": "42"})))
            .await
    );
    assert_eq!(
        harness.comms.state().session_lookups,
        vec![(CHANNEL_ID, "dm:42".to_owned())]
    );
    let output = answered(task).await;
    assert_eq!(answers(&output), &json!({"Which framework?": "Svelte"}));
    let debug = format!("{:?}", harness.controller);
    assert!(
        !debug.contains("Svelte"),
        "the controller's Debug carries an answer"
    );
    assert!(!debug.contains(&interaction_id().to_string()));
}

#[tokio::test(start_paused = true)]
async fn test_wrong_session_cannot_answer() {
    let harness = Harness::new();
    let task = harness.start(tool_input()).await;
    for session_id in [Some(OTHER_SESSION_ID), None] {
        let mut press = callback(json!(0), 0);
        press.session_id = session_id;
        assert!(harness.handle(&press).await, "{session_id:?}");
        assert_feedback(&harness.comms.last_sent(), &feedback("already_resolved"));
    }
    settle().await;
    assert!(!task.is_finished());
    assert!(
        harness.pending.resolves().is_empty(),
        "another session's tap resolved the question"
    );
    harness
        .terminal_answer("native-tool-id", &tool_input())
        .await;
    assert_eq!(harness.pending.resolves(), vec![harness.terminal_resolve()]);
    assert_eq!(finished(task).await, None);
}

#[tokio::test(start_paused = true)]
async fn test_multi_select_requires_done() {
    let harness = Harness::new();
    let task = harness.start(multi_select_input()).await;
    assert!(harness.handle(&callback(json!(0), 0)).await);
    assert_feedback(&harness.comms.last_sent(), &feedback("selected_react"));
    assert!(harness.handle(&callback(json!(1), 0)).await);
    assert_feedback(&harness.comms.last_sent(), &feedback("selected_react_vue"));
    settle().await;
    assert!(!task.is_finished());
    assert!(harness.handle(&callback(json!("done"), 0)).await);
    let output = answered(task).await;
    assert_eq!(answers(&output), &json!({"Which framework?": "React, Vue"}));
    assert_feedback(&harness.comms.last_sent(), &feedback("answered"));
}

#[tokio::test(start_paused = true)]
async fn test_native_permission_hook_and_terminal_completion() {
    // Python drives this through `_maybe_hold_open`; the route is not in this crate, so the
    // PermissionRequest (empty tool call id) and PostToolUse calls are made directly.
    let harness = Harness::new();
    let task = harness.start(tool_input()).await;
    assert_eq!(harness.comms.sent().len(), 1);
    harness.terminal_answer("native-id", &tool_input()).await;
    assert_eq!(harness.pending.resolves(), vec![harness.terminal_resolve()]);
    assert_eq!(finished(task).await, None);
    assert!(harness.handle(&callback(json!(0), 0)).await);
    assert_feedback(&harness.comms.last_sent(), &feedback("already_resolved"));
}

#[tokio::test(start_paused = true)]
async fn test_hook_cancellation_expires_question() {
    let harness = Harness::new();
    let task = harness.start(tool_input()).await;
    task.abort();
    let joined = task.await;
    assert!(
        joined
            .as_ref()
            .is_err_and(tokio::task::JoinError::is_cancelled),
        "{joined:?}"
    );

    let pending = harness.pending.clone();
    eventually("the question to expire", || {
        pending.status(interaction_id()) == Some("expired")
    })
    .await;
    let comms = harness.comms.clone();
    eventually("the keyboard to retire", || {
        comms
            .edits()
            .last()
            .is_some_and(|edit| edit.inline_keyboard.is_none())
    })
    .await;
    let (content, _) = render("single");
    assert_eq!(
        harness.comms.last_edit().content,
        format!("{content}\n{}", resolution("window_closed"))
    );
    assert!(harness.handle(&callback(json!(0), 0)).await);
    assert_feedback(&harness.comms.last_sent(), &feedback("already_resolved"));
}

#[tokio::test(start_paused = true)]
async fn test_delivery_failure_expires_question() {
    let harness = Harness::new();
    harness.comms.state().send_failure = Some("Telegram unavailable".to_owned());
    let result = harness.ask("", &tool_input()).await;
    match result {
        Err(error @ QuestionError::Delivery(_)) => {
            assert!(
                error.to_string().contains("Telegram unavailable"),
                "{error}"
            );
        }
        other => panic!("expected a delivery failure, got {other:?}"),
    }
    assert_eq!(harness.pending.session_statuses(SESSION_ID), ["expired"]);
    assert_eq!(harness.pending.lifecycle_waits(), 0);
}

#[tokio::test(start_paused = true)]
async fn test_partial_selection_refreshes_buttons_and_resolution_retires_them() {
    let harness = Harness::new();
    let input = multi_select_input();
    let task = harness.start(input.clone()).await;
    let prompt = harness.prompt();
    let (content, unselected) = render("multi");
    let (_, selected) = render("multi_react_selected");

    assert!(harness.handle(&callback(json!(0), 0)).await);
    let edit = harness.comms.last_edit();
    assert_eq!(edit.channel_name, CHANNEL);
    assert_eq!(edit.message_id, prompt.id);
    assert_eq!(edit.conversation_id, "42");
    assert_eq!(edit.content, content);
    let keyboard = edit.inline_keyboard.expect("refreshed buttons");
    assert_eq!(keyboard[0][0]["text"], json!("✓ React"));
    assert_eq!(parsed_keyboard(&keyboard), parsed_keyboard(&selected));

    assert!(harness.handle(&callback(json!(0), 0)).await);
    assert_feedback(&harness.comms.last_sent(), &feedback("selected_none"));
    let keyboard = harness
        .comms
        .last_edit()
        .inline_keyboard
        .expect("refreshed buttons");
    assert_eq!(keyboard[0][0]["text"], json!("React"));
    assert_eq!(parsed_keyboard(&keyboard), parsed_keyboard(&unselected));

    harness.terminal_answer("native-id", &input).await;
    assert_eq!(finished(task).await, None);
    let edit = harness.comms.last_edit();
    assert_eq!(edit.inline_keyboard, None);
    assert!(edit.content.contains("resolved"));
    assert_eq!(
        edit.content,
        format!("{content}\n{}", resolution("terminal"))
    );
}

#[tokio::test(start_paused = true)]
async fn test_all_questions_must_be_answered() {
    let harness = Harness::new();
    let task = harness.start(two_question_input()).await;
    assert!(harness.handle(&callback(json!(0), 0)).await);
    settle().await;
    assert!(!task.is_finished());
    assert_feedback(&harness.comms.last_sent(), &feedback("answer_remaining"));
    let (content, keyboard) = render("two_first_answered");
    let edit = harness.comms.last_edit();
    assert_eq!(edit.content, content);
    let refreshed = edit.inline_keyboard.expect("remaining buttons");
    assert_eq!(parsed_keyboard(&refreshed), parsed_keyboard(&keyboard));

    assert!(harness.handle(&callback(json!(1), 1)).await);
    let output = answered(task).await;
    assert_eq!(
        answers(&output),
        &json!({"Which framework?": "React", "Which second framework?": "Vue"})
    );
}

#[tokio::test(start_paused = true)]
async fn test_answer_clears_lifecycle_wait() {
    for source in ["telegram", "terminal"] {
        let harness = Harness::new();
        let task = harness.start(tool_input()).await;
        assert_eq!(harness.pending.lifecycle_waits(), 1, "{source}");
        if source == "telegram" {
            assert!(harness.handle(&callback(json!(0), 0)).await);
        } else {
            harness
                .terminal_answer("native-tool-id", &tool_input())
                .await;
        }
        let joined = task.await.expect("ask task joined");
        assert!(joined.is_ok(), "{source}: {joined:?}");
        assert_eq!(harness.pending.lifecycle_waits(), 0, "{source}");
    }
}

#[tokio::test(start_paused = true)]
async fn test_button_after_other_leaves_unrelated_text_for_session() {
    let harness = Harness::new();
    let task = harness.start(two_question_input()).await;
    assert!(harness.handle(&callback(json!("other"), 0)).await);
    assert!(harness.handle(&callback(json!(0), 0)).await);
    let sent_before = harness.comms.sent().len();
    let unrelated = typed("New message", json!({"chat_id": "42"}));
    assert!(
        !harness.handle(&unrelated).await,
        "unrelated text was taken from the session"
    );
    assert_eq!(
        harness.comms.sent().len(),
        sent_before,
        "unrelated text drew feedback"
    );
    assert!(harness.handle(&callback(json!(1), 1)).await);
    let output = answered(task).await;
    assert_eq!(
        answers(&output),
        &json!({"Which framework?": "React", "Which second framework?": "Vue"})
    );
}

#[tokio::test(start_paused = true)]
async fn test_invalid_prompt_leaves_terminal_path_live() {
    let invalid = fixture()["invalid_tool_inputs"].clone();
    let inputs = invalid.as_array().expect("invalid inputs");
    assert_eq!(inputs.len(), 4);
    for input in inputs {
        let harness = Harness::new();
        let result = harness.ask("", input).await;
        assert!(matches!(result, Ok(None)), "{input}: {result:?}");
        assert!(harness.comms.sent().is_empty(), "{input}");
        assert!(harness.pending.created().is_empty(), "{input}");
    }
}

#[tokio::test(start_paused = true)]
async fn test_feedback_failure_does_not_fan_answer_out() {
    let harness = Harness::new();
    let task = harness.start(tool_input()).await;
    harness.comms.state().send_failure = Some("Acknowledgement unavailable".to_owned());
    assert!(harness.handle(&callback(json!(0), 0)).await);
    let output = answered(task).await;
    assert_eq!(answers(&output), &json!({"Which framework?": "React"}));
}

#[tokio::test(start_paused = true)]
async fn test_reaction_is_not_an_other_answer() {
    let harness = Harness::new();
    let task = harness.start(tool_input()).await;
    assert!(harness.handle(&callback(json!("other"), 0)).await);
    let reaction = inbound("like", "reaction", json!({"chat_id": "42"}));
    assert!(!harness.handle(&reaction).await);
    settle().await;
    assert!(!task.is_finished());
    harness.terminal_answer("native-id", &tool_input()).await;
    assert_eq!(harness.pending.resolves(), vec![harness.terminal_resolve()]);
    assert_eq!(finished(task).await, None);
}

// ---- witnesses: prompt sealing, owned cleanup and detached refresh ------------------------
//
// Each witness holds the controller at a chosen point with a gate in a fake, so the order of
// the race it pins is fixed under paused time.

const CHANNEL_B_ID: Uuid = Uuid::from_u128(0x44444444_4444_4444_8444_444444444442);
const CHANNEL_B: &str = "telegram-b";

/// `FakePending` with gates: `wait` holds its result, and `expire` holds before expiring,
/// each until `release` is notified.
struct GatedPending {
    inner: Arc<FakePending>,
    hold_wait: bool,
    hold_expire: bool,
    release: tokio::sync::Notify,
    expire_entered: std::sync::atomic::AtomicBool,
}

impl GatedPending {
    fn new(inner: Arc<FakePending>, hold_wait: bool, hold_expire: bool) -> Arc<Self> {
        Arc::new(Self {
            inner,
            hold_wait,
            hold_expire,
            release: tokio::sync::Notify::new(),
            expire_entered: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn expire_entered(&self) -> bool {
        self.expire_entered
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl PendingInteractions for GatedPending {
    fn create<'a>(
        &'a self,
        request: NewInteraction<'a>,
    ) -> BoxFut<'a, Result<Uuid, QuestionError>> {
        self.inner.create(request)
    }

    fn wait(&self, interaction_id: Uuid) -> BoxFut<'_, InteractionResult> {
        Box::pin(async move {
            let result = self.inner.wait(interaction_id).await;
            if self.hold_wait {
                self.release.notified().await;
            }
            result
        })
    }

    fn resolve<'a>(
        &'a self,
        interaction_id: Uuid,
        decision: &'a str,
        response: Value,
    ) -> BoxFut<'a, Result<bool, QuestionError>> {
        self.inner.resolve(interaction_id, decision, response)
    }

    fn expire(&self, interaction_id: Uuid) -> BoxFut<'_, Result<(), QuestionError>> {
        Box::pin(async move {
            self.expire_entered
                .store(true, std::sync::atomic::Ordering::SeqCst);
            if self.hold_expire {
                self.release.notified().await;
            }
            self.inner.expire(interaction_id).await
        })
    }
}

/// `FakeComms` where a listed channel reports the session as no longer attached.
struct DetachableComms {
    inner: Arc<FakeComms>,
    detached: Mutex<Vec<Uuid>>,
}

impl QuestionComms for DetachableComms {
    fn list_channels(&self) -> BoxFut<'_, Result<Vec<ChannelConfig>, StoreError>> {
        self.inner.list_channels()
    }

    fn channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        self.inner.channel_by_name(name)
    }

    fn attached_destination(
        &self,
        channel_id: Uuid,
        session_id: Uuid,
    ) -> BoxFut<'_, Result<Option<String>, StoreError>> {
        if lock(&self.detached).contains(&channel_id) {
            return Box::pin(async { Ok(None) });
        }
        self.inner.attached_destination(channel_id, session_id)
    }

    fn attached_session<'a>(
        &'a self,
        channel_id: Uuid,
        destination: &'a str,
    ) -> BoxFut<'a, Result<Option<Uuid>, StoreError>> {
        self.inner.attached_session(channel_id, destination)
    }

    fn message_by_platform_id<'a>(
        &'a self,
        channel_name: &'a str,
        platform_message_id: &'a str,
        platform_destination: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        self.inner
            .message_by_platform_id(channel_name, platform_message_id, platform_destination)
    }

    fn send_message<'a>(
        &'a self,
        channel_name: &'a str,
        content: &'a str,
        session_id: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<CommsMessage, AdapterError>> {
        self.inner
            .send_message(channel_name, content, session_id, metadata)
    }

    fn edit_keyboard_message<'a>(
        &'a self,
        channel_name: &'a str,
        message_id: Uuid,
        content: &'a str,
        conversation_id: &'a str,
        inline_keyboard: Option<Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        self.inner.edit_keyboard_message(
            channel_name,
            message_id,
            content,
            conversation_id,
            inline_keyboard,
        )
    }
}

/// `Harness::start` with a chosen pending store, returning once `sends` prompts are sent.
async fn start_with(
    harness: &Harness,
    pending: Arc<dyn PendingInteractions>,
    tool_input: Value,
    sends: usize,
) -> JoinHandle<AskResult> {
    let controller = harness.controller.clone();
    let mut sent = harness.comms.sends.subscribe();
    let mut task =
        tokio::spawn(async move { controller.ask(pending, SESSION_ID, "", &tool_input).await });
    while *sent.borrow_and_update() < sends {
        tokio::select! {
            ended = &mut task => {
                panic!("Question ended before sending its prompts: {ended:?}");
            }
            changed = sent.changed() => changed.expect("send watch open"),
        }
    }
    task
}

#[tokio::test(start_paused = true)]
async fn test_witness_late_tap_after_terminal_win_is_resolved() {
    let harness = Harness::new();
    let gated = GatedPending::new(harness.pending.clone(), true, false);
    let input = two_question_input();
    let task = start_with(&harness, gated.clone(), input.clone(), 1).await;
    harness.terminal_answer("native-tool-id", &input).await;

    // The ask is still held in its wait, so its cleanup has not run.
    assert!(harness.handle(&callback(json!(0), 0)).await);
    assert_feedback(&harness.comms.last_sent(), &feedback("already_resolved"));
    assert!(
        harness
            .comms
            .edits()
            .iter()
            .all(|edit| !edit.content.contains("Answer: React")),
        "a tap after the terminal won changed the answers"
    );
    gated.release.notify_one();
    assert_eq!(finished(task).await, None);
}

#[tokio::test(start_paused = true)]
async fn test_witness_terminal_answer_after_telegram_win_skips_resolve() {
    let harness = Harness::new();
    let gated = GatedPending::new(harness.pending.clone(), true, false);
    let task = start_with(&harness, gated.clone(), tool_input(), 1).await;
    assert!(harness.handle(&callback(json!(0), 0)).await);
    assert_feedback(&harness.comms.last_sent(), &feedback("answered"));
    let resolves = harness.pending.resolves();
    assert_eq!(resolves.len(), 1);

    harness
        .terminal_answer("native-tool-id", &tool_input())
        .await;
    assert_eq!(
        harness.pending.resolves(),
        resolves,
        "terminal completion resolved a prompt Telegram already settled"
    );
    gated.release.notify_one();
    let output = answered(task).await;
    assert_eq!(answers(&output), &json!({"Which framework?": "React"}));
}

#[tokio::test(start_paused = true)]
async fn test_witness_cancel_during_cleanup_still_retires() {
    let harness = Harness::new();
    let gated = GatedPending::new(harness.pending.clone(), false, true);
    let task = start_with(&harness, gated.clone(), tool_input(), 1).await;
    harness
        .terminal_answer("native-tool-id", &tool_input())
        .await;
    let held = gated.clone();
    eventually("cleanup to reach expire", || held.expire_entered()).await;

    // Cancel the hook while its cleanup is held mid-expire, then let the cleanup go on.
    task.abort();
    let joined = task.await;
    assert!(
        joined.is_err(),
        "the ask finished while its cleanup was held: {joined:?}"
    );
    gated.release.notify_one();

    let comms = harness.comms.clone();
    eventually("the keyboard to retire after cancellation", || {
        comms
            .edits()
            .last()
            .is_some_and(|edit| edit.inline_keyboard.is_none())
    })
    .await;
    let (content, _) = render("single");
    assert_eq!(
        harness.comms.last_edit().content,
        format!("{content}\n{}", resolution("terminal"))
    );
    assert_eq!(harness.controller.open_prompts(), 0);
}

#[tokio::test(start_paused = true)]
async fn test_witness_refresh_after_detach_retires_without_content() {
    let inner = Arc::new(FakeComms::new());
    inner.state().channels.push(ChannelConfig {
        id: CHANNEL_B_ID,
        name: CHANNEL_B.to_owned(),
        ..telegram_channel()
    });
    let comms = Arc::new(DetachableComms {
        inner: inner.clone(),
        detached: Mutex::new(Vec::new()),
    });
    let harness = Harness {
        controller: Arc::new(TelegramQuestionController::new(comms.clone())),
        pending: Arc::new(FakePending::default()),
        comms: inner,
    };
    let task = start_with(&harness, harness.pending.clone(), two_question_input(), 2).await;
    let sent = harness.comms.sent();
    let (detached_id, attached_id) = (sent[0].id, sent[1].id);
    lock(&comms.detached).push(CHANNEL_ID);

    // Chat B, still attached, answers the first question by button and the second by Other.
    let mut press = callback(json!(0), 0);
    press.channel_id = CHANNEL_B_ID;
    let handled = harness.controller.handle(CHANNEL_B, &press).await;
    assert!(matches!(handled, Ok(true)), "{handled:?}");
    let mut other = callback(json!("other"), 1);
    other.channel_id = CHANNEL_B_ID;
    let handled = harness.controller.handle(CHANNEL_B, &other).await;
    assert!(matches!(handled, Ok(true)), "{handled:?}");
    let mut text = typed("Svelte", json!({"chat_id": "42"}));
    text.channel_id = CHANNEL_B_ID;
    let handled = harness.controller.handle(CHANNEL_B, &text).await;
    assert!(matches!(handled, Ok(true)), "{handled:?}");
    let output = answered(task).await;
    assert_eq!(
        answers(&output),
        &json!({"Which framework?": "React", "Which second framework?": "Svelte"})
    );

    let edits = harness.comms.edits();
    let retired: Vec<&Edit> = edits
        .iter()
        .filter(|e| e.message_id == detached_id)
        .collect();
    assert!(
        !retired.is_empty(),
        "the detached message was never retired"
    );
    let retirements = [resolution("window_closed"), resolution("telegram")];
    for edit in &retired {
        assert_eq!(edit.inline_keyboard, None, "a detached message got buttons");
        assert!(
            retirements.contains(&edit.content),
            "a detached message got prompt or answer text: {:?}",
            edit.content
        );
    }
    assert_eq!(
        retired.last().map(|e| e.content.clone()),
        Some(resolution("telegram"))
    );
    let last_attached = edits
        .iter()
        .rev()
        .find(|e| e.message_id == attached_id)
        .expect("the attached message was refreshed");
    assert!(last_attached.content.contains("Answer: Svelte"));
}

#[tokio::test(start_paused = true)]
async fn test_witness_replacement_channel_cannot_answer_old_delivery() {
    const REPLACEMENT_ID: Uuid = Uuid::from_u128(0x44444444_4444_4444_8444_444444444443);
    let harness = Harness::new();
    let task = harness.start(tool_input()).await;

    // The channel is replaced: same name and same attached destination, new id.
    harness.comms.state().channels = vec![ChannelConfig {
        id: REPLACEMENT_ID,
        ..telegram_channel()
    }];
    let mut press = callback(json!(0), 0);
    press.channel_id = REPLACEMENT_ID;
    assert!(harness.handle(&press).await, "the press must stay consumed");
    assert_feedback(&harness.comms.last_sent(), &feedback("already_resolved"));
    assert!(
        harness.pending.resolves().is_empty(),
        "a replacement channel answered the old delivery"
    );
    settle().await;
    assert!(!task.is_finished());

    harness
        .terminal_answer("native-tool-id", &tool_input())
        .await;
    assert_eq!(harness.pending.resolves(), vec![harness.terminal_resolve()]);
    assert_eq!(finished(task).await, None);
}
