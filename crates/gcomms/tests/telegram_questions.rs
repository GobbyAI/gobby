//! Question buttons answer a pending interaction without taking over terminal input. Each
//! test is the counterpart of the same-named case in
//! `tests/communications/test_telegram_questions.py`. `fixtures/telegram_questions.json` holds
//! what Python's `_render` produced for each prompt state, with interaction id
//! `00000000-0000-4000-8000-000000000001`, plus the resolution and feedback texts.
//!
//! The pending interaction store and the communications manager are fakes: Python's rows in
//! `pending_interactions` and its lifecycle waits are read here from the fake store's state.

#[path = "common/inbound_sink.rs"]
pub mod drain_support;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_comms::adapter::AdapterError;
use gobby_comms::inbound::{
    AppliedQuestion, OperatorQuestionClaim, OperatorQuestionFeedback, QuestionRoute,
};
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::polling::InboundSink;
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

use drain_support::{Effect as DrainEffect, Fixture as DrainFixture, QuestionEffect};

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
    resolve_failures: usize,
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
            {
                let mut state = lock(&self.state);
                state
                    .resolves
                    .push((interaction_id, decision.to_owned(), response.clone()));
                if state.resolve_failures > 0 {
                    state.resolve_failures -= 1;
                    return Err(QuestionError::Pending("fixture write failure".into()));
                }
            }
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
    binding: Option<(Uuid, String)>,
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
                binding: Some((SESSION_ID, "dm:42".to_owned())),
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

    fn send_selected(
        &self,
        channel_name: &str,
        expected_channel_id: Option<Uuid>,
        content: &str,
        session_id: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> Result<CommsMessage, AdapterError> {
        let mut state = self.state();
        if let Some(failure) = &state.send_failure {
            return Err(AdapterError::Transient(failure.clone()));
        }
        let channel = state
            .channels
            .iter()
            .find(|channel| channel.name == channel_name);
        if let Some(expected) = expected_channel_id
            && !channel.is_some_and(|channel| channel.enabled && channel.id == expected)
        {
            return Err(AdapterError::Unsupported);
        }
        let index = u128::try_from(state.sent.len()).expect("count");
        let message = CommsMessage {
            id: Uuid::from_u128(0x66666666_6666_4666_8666_000000000000 + index),
            channel_id: channel.map_or(Uuid::nil(), |channel| channel.id),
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
        };
        state.sent.push(message.clone());
        self.sends.send_replace(state.sent.len());
        Ok(message)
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
            Ok(state
                .binding
                .as_ref()
                .filter(|(holder, _)| *holder == session_id)
                .map(|(_, destination)| destination.clone()))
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
            Ok(state
                .binding
                .as_ref()
                .filter(|(_, bound_destination)| bound_destination == destination)
                .map(|(holder, _)| *holder))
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
        Box::pin(
            async move { self.send_selected(channel_name, None, content, session_id, metadata) },
        )
    }

    fn send_question_feedback<'a>(
        &'a self,
        channel_name: &'a str,
        expected_channel_id: Uuid,
        content: &'a str,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            self.send_selected(
                channel_name,
                Some(expected_channel_id),
                content,
                None,
                metadata,
            )?;
            Ok(())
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
    harness.comms.state().binding = Some((SESSION_ID, "topic:42:117".to_owned()));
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
    harness.comms.state().binding = None;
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
async fn typed_question_classification_has_no_feedback_and_tracks_terminal_outcomes() {
    let harness = Harness::new();
    let input = tool_input();
    let task = harness.start(input.clone()).await;
    let channel = telegram_channel();
    let ordinary = typed("ordinary", json!({"chat_id": "42"}));
    assert_eq!(
        harness
            .controller
            .classify(&channel, &ordinary)
            .await
            .unwrap(),
        QuestionRoute::NoMatch
    );

    let prompt = harness.prompt();
    harness.comms.state().stored_reply_source = Some(prompt.clone());
    let reply = typed(
        "answer",
        json!({"chat_id": "42", "reply_to_message_id": "prompt"}),
    );
    let initial_sends = harness.comms.sent().len();
    assert_eq!(
        harness.controller.classify(&channel, &reply).await.unwrap(),
        QuestionRoute::Terminal(OperatorQuestionFeedback::ChooseOther)
    );
    let mut wrong_holder = reply.clone();
    wrong_holder.session_id = Some(OTHER_SESSION_ID);
    assert_eq!(
        harness
            .controller
            .classify(&channel, &wrong_holder)
            .await
            .unwrap(),
        QuestionRoute::Terminal(OperatorQuestionFeedback::AlreadyResolved)
    );
    assert_eq!(harness.comms.sent().len(), initial_sends);

    assert!(harness.handle(&callback(json!("other"), 0)).await);
    let sends_after_other = harness.comms.sent().len();
    let empty = typed(" \n ", json!({"chat_id": "42"}));
    assert_eq!(
        harness.controller.classify(&channel, &empty).await.unwrap(),
        QuestionRoute::Terminal(OperatorQuestionFeedback::None)
    );
    let QuestionRoute::Answer(OperatorQuestionClaim::Answer {
        delivery_message_id,
        session_id,
        question_key,
        ..
    }) = harness.controller.classify(&channel, &reply).await.unwrap()
    else {
        panic!("a bound Other answer is a claim");
    };
    assert_eq!(delivery_message_id, prompt.id);
    assert_eq!(session_id, SESSION_ID);
    assert_eq!(question_key, "Which framework?");
    assert_eq!(harness.comms.sent().len(), sends_after_other);
    assert!(harness.pending.resolves().is_empty());

    // The chat has moved to another session: a reply to the question still answers it.
    harness.comms.state().binding = Some((OTHER_SESSION_ID, "dm:42".into()));
    assert!(matches!(
        harness.controller.classify(&channel, &reply).await.unwrap(),
        QuestionRoute::Answer(_)
    ));
    harness.terminal_answer("native-tool-id", &input).await;
    assert_eq!(finished(task).await, None);
    assert_eq!(
        harness.controller.classify(&channel, &reply).await.unwrap(),
        QuestionRoute::Terminal(OperatorQuestionFeedback::AlreadyResolved)
    );
}

fn bound_question_claim(harness: &Harness, message: &CommsMessage) -> OperatorQuestionClaim {
    OperatorQuestionClaim::Answer {
        message_id: message.id,
        channel_id: CHANNEL_ID,
        chat_id: "42".into(),
        thread_id: None,
        session_id: SESSION_ID,
        interaction_id: interaction_id(),
        delivery_message_id: harness.prompt().id,
        question_index: 0,
        question_key: "Which framework?".into(),
    }
}

/// The whole text is pinned: it names no session, project or path.
#[tokio::test]
async fn offline_notice_says_the_message_is_kept_and_a_failed_send_is_not_retried() {
    let harness = Harness::new();
    let channel = telegram_channel();
    let notice = OperatorQuestionFeedback::AgentOffline;
    harness
        .controller
        .operator_feedback(&channel, "42", Some("9"), notice)
        .await;
    let sent = harness.comms.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].content,
        "The agent for this chat is offline. Your message is kept and will be delivered when \
         the agent resumes. Use /agent to choose another agent."
    );
    assert_eq!(sent[0].metadata_json["platform_destination"], "42");
    assert_eq!(sent[0].metadata_json["thread_id"], "9");

    harness.comms.state().send_failure = Some("Telegram unavailable".to_owned());
    harness
        .controller
        .operator_feedback(&channel, "42", Some("9"), notice)
        .await;
    harness.comms.state().send_failure = None;
    assert_eq!(harness.comms.sent().len(), 1);
}

#[tokio::test]
async fn operator_question_feedback_stays_off_a_same_name_replacement() {
    let harness = Harness::new();
    let original = telegram_channel();
    let feedback = OperatorQuestionFeedback::AlreadyResolved;
    harness
        .controller
        .operator_feedback(&original, "42", None, feedback)
        .await;
    assert_eq!(harness.comms.last_sent().channel_id, original.id);

    let replacement = ChannelConfig {
        id: Uuid::new_v4(),
        ..original.clone()
    };
    harness.comms.state().channels = vec![replacement.clone()];
    harness
        .controller
        .operator_feedback(&original, "42", None, feedback)
        .await;
    let messages = harness.comms.sent();
    assert!(
        messages
            .iter()
            .all(|message| message.channel_id != replacement.id)
    );
    assert_eq!(messages.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn question_claim_rechecks_original_binding_before_retrying_a_failed_resolution() {
    let harness = Harness::new();
    let task = harness.start(two_question_input()).await;
    assert!(harness.handle(&callback(json!("other"), 0)).await);
    assert!(harness.handle(&callback(json!(0), 1)).await);
    let channel = telegram_channel();
    let message = typed("Svelte", json!({"chat_id": "42"}));
    let claim = bound_question_claim(&harness, &message);
    lock(&harness.pending.state).resolve_failures = 1;
    assert!(matches!(
        harness
            .controller
            .apply_claim(&channel, &message, &claim)
            .await,
        Err(QuestionError::Pending(_))
    ));
    assert_eq!(harness.pending.resolves().len(), 1);
    assert!(harness.pending.response(interaction_id()).is_none());

    for (key, invalid) in [
        ("session_id", json!(OTHER_SESSION_ID)),
        ("delivery_message_id", json!(Uuid::new_v4())),
        ("chat_id", json!("43")),
        ("thread_id", json!("9")),
        ("question_key", json!("different question")),
        ("question_index", json!(1)),
    ] {
        let mut tampered = serde_json::to_value(&claim).unwrap();
        tampered[key] = invalid;
        let tampered = serde_json::from_value(tampered).unwrap();
        assert_eq!(
            harness
                .controller
                .apply_claim(&channel, &message, &tampered)
                .await
                .unwrap(),
            AppliedQuestion::Stale
        );
    }
    assert_eq!(harness.pending.resolves().len(), 1);
    harness.comms.state().binding = Some((OTHER_SESSION_ID, "dm:42".into()));
    assert_eq!(
        harness
            .controller
            .apply_claim(&channel, &message, &claim)
            .await
            .unwrap(),
        AppliedQuestion::Applied
    );
    let output = answered(task).await;
    assert_eq!(answers(&output)["Which framework?"], "Svelte");
    assert_eq!(answers(&output).as_object().unwrap().len(), 2);
    let attempts = harness.pending.resolves();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0], attempts[1]);
}

#[tokio::test(start_paused = true)]
async fn question_claim_cannot_apply_after_other_moves_to_a_different_question() {
    let harness = Harness::new();
    let input = two_question_input();
    let task = harness.start(input.clone()).await;
    assert!(harness.handle(&callback(json!("other"), 0)).await);
    let channel = telegram_channel();
    let message = typed("first answer", json!({"chat_id": "42"}));
    let QuestionRoute::Answer(claim) = harness
        .controller
        .classify(&channel, &message)
        .await
        .unwrap()
    else {
        panic!("Other selected for the first question");
    };
    assert!(harness.handle(&callback(json!("other"), 1)).await);
    assert_eq!(
        harness
            .controller
            .apply_claim(&channel, &message, &claim)
            .await
            .unwrap(),
        AppliedQuestion::Stale
    );
    assert!(harness.pending.resolves().is_empty());
    assert!(
        harness
            .handle(&typed("second answer", json!({"chat_id": "42"})))
            .await
    );
    assert!(
        harness.pending.resolves().is_empty(),
        "stale claim did not fill the first answer"
    );
    harness.terminal_answer("native-tool-id", &input).await;
    assert_eq!(finished(task).await, None);
}

#[tokio::test(start_paused = true)]
async fn operator_drain_classifies_terminal_replies_with_the_registered_controller() {
    for case in [
        "missing prompt",
        "different session",
        "resolved",
        "no longer attached",
        "stale explicit reply",
        "no Other",
        "empty Other",
    ] {
        let (harness, drain, channel) = question_drain_fixture();
        let input = tool_input();
        let gated = GatedPending::new(harness.pending.clone(), true, false);
        let task = start_with(&harness, gated.clone(), input.clone(), 1).await;
        let mut source = harness.prompt();
        let mut reply = explicit_question_reply(channel.id);
        let target = if case == "different session" {
            OTHER_SESSION_ID
        } else {
            SESSION_ID
        };
        let code = match case {
            "missing prompt" => {
                source.metadata_json["pending_question_id"] = json!(Uuid::new_v4());
                OperatorQuestionFeedback::AlreadyResolved
            }
            "resolved" => {
                harness.terminal_answer("native-tool-id", &input).await;
                OperatorQuestionFeedback::AlreadyResolved
            }
            "stale explicit reply" => {
                source.id = Uuid::new_v4();
                OperatorQuestionFeedback::ChooseOther
            }
            "no longer attached" => {
                harness.comms.state().binding = None;
                OperatorQuestionFeedback::ChooseOther
            }
            "no Other" => OperatorQuestionFeedback::ChooseOther,
            "empty Other" => {
                select_other(&harness.controller, &channel, 0).await;
                reply.content = " \n ".into();
                reply
                    .metadata_json
                    .as_object_mut()
                    .unwrap()
                    .remove("reply_to_message_id");
                OperatorQuestionFeedback::None
            }
            _ => OperatorQuestionFeedback::AlreadyResolved,
        };
        harness.comms.state().stored_reply_source = Some(source);
        {
            let mut state = drain.state.lock().unwrap();
            state.operator_target = Some(target);
            state.rows.push(reply.clone());
        }

        drain
            .sink
            .drain_operator_messages(&channel.name)
            .await
            .unwrap();

        {
            let state = drain.state.lock().unwrap();
            let row = &state.rows[0];
            assert!(
                row.metadata_json.get("operator_pending").is_none(),
                "{case}"
            );
            assert_eq!(row.session_id, Some(target), "{case}");
            assert_eq!(
                row.metadata_json["operator_question"]["kind"], "terminal",
                "{case}"
            );
            assert_eq!(
                row.metadata_json["operator_question"]["feedback"],
                serde_json::to_value(code).unwrap(),
                "{case}"
            );
            let mut expected = vec![
                QuestionEffect::Classify(reply.id),
                QuestionEffect::Claim(reply.id),
                QuestionEffect::Complete(reply.id, target),
            ];
            if code != OperatorQuestionFeedback::None {
                expected.push(QuestionEffect::Feedback("42".into(), None, code));
            }
            assert_eq!(state.question_effects, expected, "{case}");
            assert!(
                !state
                    .effects
                    .iter()
                    .any(|effect| matches!(effect, DrainEffect::OperatorAction { .. })),
                "{case}"
            );
        }
        assert_eq!(
            harness.pending.resolves().len(),
            usize::from(case == "resolved"),
            "{case}"
        );
        harness.terminal_answer("native-tool-id", &input).await;
        gated.release.notify_one();
        assert_eq!(finished(task).await, None);
    }
}

#[tokio::test(start_paused = true)]
async fn operator_drain_completes_a_stale_claim_when_other_changes_during_claim_write() {
    let (harness, drain, channel) = question_drain_fixture();
    let input = two_question_input();
    let task = harness.start(input.clone()).await;
    select_other(&harness.controller, &channel, 0).await;
    let mut reply = explicit_question_reply(channel.id);
    reply
        .metadata_json
        .as_object_mut()
        .unwrap()
        .remove("reply_to_message_id");
    {
        let controller = harness.controller.clone();
        let channel = channel.clone();
        let mut state = drain.state.lock().unwrap();
        state.rows.push(reply.clone());
        state.claim_hook = Some(Box::new(move || {
            Box::pin(async move {
                select_other(&controller, &channel, 1).await;
            })
        }));
    }

    drain
        .sink
        .drain_operator_messages(&channel.name)
        .await
        .unwrap();

    {
        let state = drain.state.lock().unwrap();
        let row = &state.rows[0];
        assert!(row.metadata_json.get("operator_pending").is_none());
        assert_eq!(row.metadata_json["operator_question"]["question_index"], 0);
        assert_eq!(row.session_id, Some(SESSION_ID));
        assert_eq!(
            state.question_effects,
            [
                QuestionEffect::Classify(reply.id),
                QuestionEffect::Claim(reply.id),
                QuestionEffect::Apply(reply.id),
                QuestionEffect::Complete(reply.id, SESSION_ID),
                QuestionEffect::Feedback(
                    "42".into(),
                    None,
                    OperatorQuestionFeedback::AlreadyResolved
                ),
            ]
        );
        assert!(
            !state
                .effects
                .iter()
                .any(|effect| matches!(effect, DrainEffect::OperatorAction { .. }))
        );
    }
    assert!(harness.pending.resolves().is_empty());
    let mut next = typed("second answer", json!({"chat_id": "42"}));
    next.channel_id = channel.id;
    assert!(
        harness
            .controller
            .handle(&channel.name, &next)
            .await
            .unwrap()
    );
    assert!(
        harness.pending.resolves().is_empty(),
        "stale answer did not fill the first question"
    );
    harness.terminal_answer("native-tool-id", &input).await;
    assert_eq!(finished(task).await, None);
}

#[tokio::test(start_paused = true)]
async fn supplied_operator_claim_for_a_real_prompt_is_classified_as_fresh_input() {
    let (harness, drain, channel) = question_drain_fixture();
    let input = tool_input();
    let task = harness.start(input.clone()).await;
    let prompt = harness.prompt();
    harness.comms.state().stored_reply_source = Some(prompt.clone());
    let mut inbound = drain_support::telegram("supplied-real-claim", "operator", "private");
    inbound.platform_destination = "42".into();
    inbound.content = "unsolicited answer".into();
    inbound
        .metadata
        .insert("reply_to_message_id".into(), json!("prompt"));
    inbound.metadata.insert(
        "operator_question".into(),
        json!({
            "kind": "answer", "message_id": Uuid::new_v4(), "channel_id": channel.id,
            "chat_id": "42", "thread_id": null, "session_id": SESSION_ID,
            "interaction_id": interaction_id(), "delivery_message_id": prompt.id,
            "question_index": 0, "question_key": "Which framework?",
        }),
    );

    let handled = drain
        .sink
        .handle_inbound(&channel.name, vec![inbound])
        .await
        .unwrap();

    assert_eq!(handled.len(), 1);
    assert!(!handled[0].metadata.contains_key("operator_question"));
    {
        let state = drain.state.lock().unwrap();
        let [row] = state.rows.as_slice() else {
            panic!("one inbound row")
        };
        assert_eq!(row.metadata_json["operator_question"]["kind"], "terminal");
        assert_eq!(
            row.metadata_json["operator_question"]["feedback"],
            "choose_other"
        );
        assert!(row.metadata_json.get("operator_pending").is_none());
        assert_eq!(
            state.question_effects,
            [
                QuestionEffect::Classify(row.id),
                QuestionEffect::Claim(row.id),
                QuestionEffect::Complete(row.id, SESSION_ID),
                QuestionEffect::Feedback("42".into(), None, OperatorQuestionFeedback::ChooseOther),
            ]
        );
        assert!(
            !state
                .effects
                .iter()
                .any(|effect| matches!(effect, DrainEffect::OperatorAction { .. }))
        );
    }
    assert!(harness.pending.resolves().is_empty());
    harness.terminal_answer("native-tool-id", &input).await;
    assert_eq!(finished(task).await, None);
}

fn question_drain_fixture() -> (Harness, DrainFixture, ChannelConfig) {
    let harness = Harness::new();
    let drain = DrainFixture::new(
        "telegram",
        json!({"allow_from": ["operator"], "operator_project_id": "test-project"}),
        false,
    );
    let channel = {
        let mut state = drain.state.lock().unwrap();
        state.operator_target = Some(SESSION_ID);
        for holder in [SESSION_ID, OTHER_SESSION_ID] {
            state
                .sessions
                .insert(holder, drain_support::session(holder, "active"));
        }
        state.question_controller = Some(harness.controller.clone());
        state.channel.clone()
    };
    harness.comms.state().channels = vec![channel.clone()];
    (harness, drain, channel)
}

fn explicit_question_reply(channel_id: Uuid) -> CommsMessage {
    let mut row = typed(
        "a pending reply",
        json!({
            "chat_id": "42", "platform_destination": "42", "reply_to_message_id": "prompt",
            "operator_pending": true,
        }),
    );
    row.channel_id = channel_id;
    row.session_id = None;
    row
}

async fn select_other(
    controller: &TelegramQuestionController,
    channel: &ChannelConfig,
    index: u64,
) {
    let mut button = callback(json!("other"), index);
    button.channel_id = channel.id;
    assert!(controller.handle(&channel.name, &button).await.unwrap());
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

/// Of the place an answer comes from, only the channel's id counts, as Josh decided for #27264.
#[tokio::test(start_paused = true)]
async fn an_answer_counts_after_the_chat_moved_on() {
    let harness = Harness::new();
    let task = harness.start(two_question_input()).await;
    let prompt = harness.prompt();
    harness.comms.state().binding = None;

    let elsewhere = [
        ("chat_id", json!("43")),
        ("message_thread_id", json!("9")),
        ("callback_source_id", json!(Uuid::new_v4())),
        ("callback_session_id", json!(OTHER_SESSION_ID)),
    ];
    let mut press = callback(json!(0), 0);
    let mut other = callback(json!("other"), 1);
    for (key, value) in elsewhere {
        press.metadata_json[key] = value.clone();
        other.metadata_json[key] = value;
    }
    for (message, answer) in [(&press, "answer_remaining"), (&other, "reply_with_answer")] {
        assert!(harness.handle(message).await);
        assert_eq!(harness.comms.last_sent().content, feedback(answer));
    }

    harness.comms.state().stored_reply_source = Some(prompt);
    let reply = json!({"chat_id": "42", "reply_to_message_id": "prompt"});
    assert!(harness.handle(&typed("Svelte", reply)).await);
    let output = answered(task).await;
    assert_eq!(
        answers(&output),
        &json!({"Which framework?": "React", "Which second framework?": "Svelte"})
    );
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

    fn send_question_feedback<'a>(
        &'a self,
        channel_name: &'a str,
        expected_channel_id: Uuid,
        content: &'a str,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        self.inner
            .send_question_feedback(channel_name, expected_channel_id, content, metadata)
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
async fn test_witness_every_copy_shows_the_answers_after_a_detach() {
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
    let copy = |message_id: Uuid| -> Vec<(String, bool)> {
        let of_copy = edits.iter().filter(|e| e.message_id == message_id);
        of_copy
            .map(|e| (e.content.clone(), e.inline_keyboard.is_some()))
            .collect()
    };
    let detached = copy(detached_id);
    assert_eq!(detached, copy(attached_id), "the copies differ");
    assert!(detached[0].1, "a partial answer keeps the buttons");
    let (last, buttons) = detached.last().expect("the copies were refreshed");
    assert!(last.contains("Answer: React") && last.contains("Answer: Svelte"));
    assert!(last.ends_with(&resolution("telegram")), "{last}");
    assert!(!buttons, "the resolved question kept its buttons");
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
