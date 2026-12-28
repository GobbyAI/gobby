//! Inbound Telegram messages reach their live terminal session through the mailbox. Each test
//! is the counterpart of the same-named case in `tests/communications/test_telegram_actions.py`
//! (its inbound cases; the agent menu cases belong to a later port). A parametrized Python
//! case runs each of its parameters here, each on a fresh harness.
//!
//! The communications manager, session manager, mailbox and responder are one fake: Python's
//! `MagicMock` call records are read here from the fake's state. Python's string ids
//! (`"stored-identity"`, `"message-text-answer"`) are fixed UUIDs, since the native columns are
//! UUIDs.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Utc};
use gobby_comms::adapter::AdapterError;
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::store::StoreError;
use gobby_comms::telegram_actions::{
    ActionComms, ActionError, ActionSession, MailboxDelivery, MailboxReceipt, OperatorConversation,
    StoredAttachment, TelegramActionController,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const SESSION_ID: Uuid = Uuid::from_u128(0x11111111_1111_4111_8111_111111111111);
const PROJECT_ID: Uuid = Uuid::from_u128(0x22222222_2222_4222_8222_222222222222);
const CHANNEL_ID: Uuid = Uuid::from_u128(0x33333333_3333_4333_8333_333333333333);
/// Python's `"stored-identity"`.
const IDENTITY_ID: Uuid = Uuid::from_u128(0x44444444_4444_4444_8444_444444444444);
const SYSTEM_SESSION_ID: Uuid = Uuid::from_u128(0x55555555_5555_4555_8555_555555555555);
/// Python's `"another-recipient"` where the field is a UUID.
const OTHER_ID: Uuid = Uuid::from_u128(0x66666666_6666_4666_8666_666666666666);
/// Python's `"message-<content_type>-<content>"`.
const MESSAGE_ID: Uuid = Uuid::from_u128(0x77777777_7777_4777_8777_777777777777);
const CHANNEL: &str = "telegram-main";

const EXPIRED_REPLY: &str = "Session #7 is no longer active; this message was not delivered to it.";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn created_at() -> DateTime<Utc> {
    DateTime::from_timestamp(1_785_441_600, 0).expect("timestamp")
}

fn channel() -> ChannelConfig {
    let mut config_json = Map::new();
    config_json.insert("allow_from".to_owned(), json!(["42"]));
    ChannelConfig {
        id: CHANNEL_ID,
        channel_type: "telegram".to_owned(),
        name: CHANNEL.to_owned(),
        enabled: true,
        config_json,
        webhook_secret: None,
    }
}

/// Python's `_message`: a private-chat inbound message from user 42 naming the session.
fn message_for(
    content: &str,
    content_type: &str,
    metadata: Value,
    session_id: Option<Uuid>,
) -> CommsMessage {
    let mut metadata_json = json!({
        "chat_id": "chat-1",
        "conversation_type": "private",
        "external_user_id": "42",
    });
    for (key, value) in metadata.as_object().expect("metadata object") {
        metadata_json[key] = value.clone();
    }
    CommsMessage {
        id: MESSAGE_ID,
        channel_id: CHANNEL_ID,
        direction: Direction::Inbound,
        content: content.to_owned(),
        created_at: created_at(),
        identity_id: Some(IDENTITY_ID),
        content_type: content_type.to_owned(),
        platform_message_id: Some(format!("platform-{content_type}-{content}")),
        platform_thread_id: None,
        session_id,
        status: "received".to_owned(),
        error: None,
        metadata_json,
    }
}

fn message(content: &str, content_type: &str, metadata: Value) -> CommsMessage {
    message_for(content, content_type, metadata, Some(SESSION_ID))
}

fn text(content: &str) -> CommsMessage {
    message(content, "text", json!({}))
}

/// An outbound post the inbound message may reply to, sent to `chat-1`.
fn outbound(id: u128, content: &str, platform_message_id: Option<&str>) -> CommsMessage {
    CommsMessage {
        id: Uuid::from_u128(id),
        channel_id: CHANNEL_ID,
        direction: Direction::Outbound,
        content: content.to_owned(),
        created_at: created_at(),
        identity_id: None,
        content_type: "text".to_owned(),
        platform_message_id: platform_message_id.map(str::to_owned),
        platform_thread_id: None,
        session_id: Some(SESSION_ID),
        status: "sent".to_owned(),
        error: None,
        metadata_json: json!({"platform_destination": "chat-1"}),
    }
}

/// Python's `_source_message`.
fn source_message() -> CommsMessage {
    outbound(
        0x88888888_8888_4888_8888_888888888888,
        "Index docs - Paused",
        Some("900"),
    )
}

/// A terminal session (Python's `source="claude"` or `"codex"`).
fn terminal_session(status: &str, seq_num: Option<i64>) -> ActionSession {
    ActionSession {
        id: SESSION_ID,
        seq_num,
        status: status.to_owned(),
        terminal: true,
    }
}

fn operator() -> OperatorConversation {
    OperatorConversation {
        conversation_id: "dm:chat-1".to_owned(),
        session_id: Some(SESSION_ID),
        identity_id: Some(IDENTITY_ID),
    }
}

fn queued_wake(reason: &str) -> MailboxReceipt {
    MailboxReceipt {
        recipient: SESSION_ID,
        wake_results: vec![json!({
            "session_id": SESSION_ID.to_string(),
            "delivered": false,
            "skipped": reason,
        })],
    }
}

// ---- collaborators ------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct Feedback {
    content: String,
    session_id: Option<Uuid>,
}

struct CommsState {
    channels: Vec<ChannelConfig>,
    resolved: Option<Uuid>,
    sessions: Vec<ActionSession>,
    operator: Option<OperatorConversation>,
    will_respond: bool,
    source: Option<CommsMessage>,
    attachments: Vec<StoredAttachment>,
    receipt: MailboxReceipt,
    mailbox_failure: bool,
    resolve_calls: Vec<(String, Option<Uuid>)>,
    respond_checks: Vec<Uuid>,
    attachment_lookups: Vec<Uuid>,
    deliveries: Vec<MailboxDelivery>,
    sent: Vec<Feedback>,
}

/// Python's `_controller` mocks in one: the channel is found, the session is a paused
/// terminal, a reply's source is `_source_message`, the mailbox accepts with no wake result,
/// the responder would not answer, and no operator conversation is enrolled.
struct FakeComms {
    state: Mutex<CommsState>,
}

impl FakeComms {
    fn new() -> Self {
        Self {
            state: Mutex::new(CommsState {
                channels: vec![channel()],
                resolved: None,
                sessions: vec![terminal_session("paused", None)],
                operator: None,
                will_respond: false,
                source: Some(source_message()),
                attachments: Vec::new(),
                receipt: MailboxReceipt {
                    recipient: SESSION_ID,
                    wake_results: Vec::new(),
                },
                mailbox_failure: false,
                resolve_calls: Vec::new(),
                respond_checks: Vec::new(),
                attachment_lookups: Vec::new(),
                deliveries: Vec::new(),
                sent: Vec::new(),
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, CommsState> {
        lock(&self.state)
    }

    fn deliveries(&self) -> Vec<MailboxDelivery> {
        self.state().deliveries.clone()
    }

    /// The one mailbox send (Python's `mailbox.send.assert_awaited_once()` then
    /// `await_args.kwargs`).
    fn delivery(&self) -> MailboxDelivery {
        let deliveries = self.deliveries();
        assert_eq!(deliveries.len(), 1, "expected one mailbox send");
        deliveries[0].clone()
    }

    fn sent(&self) -> Vec<Feedback> {
        self.state().sent.clone()
    }

    /// The one feedback send (Python's `manager.send_message.assert_awaited_once()`).
    fn feedback(&self) -> Feedback {
        let sent = self.sent();
        assert_eq!(sent.len(), 1, "expected one feedback send");
        sent[0].clone()
    }
}

impl ActionComms for FakeComms {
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

    fn resolve_session_reference<'a>(
        &'a self,
        reference: &'a str,
        project_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<Option<Uuid>, StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state.resolve_calls.push((reference.to_owned(), project_id));
            Ok(state.resolved)
        })
    }

    fn session(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<ActionSession>, StoreError>> {
        Box::pin(async move {
            Ok(self
                .state()
                .sessions
                .iter()
                .find(|s| s.id == session_id)
                .cloned())
        })
    }

    fn mailbox_send(
        &self,
        delivery: MailboxDelivery,
    ) -> BoxFut<'_, Result<MailboxReceipt, ActionError>> {
        Box::pin(async move {
            let mut state = self.state();
            state.deliveries.push(delivery);
            if state.mailbox_failure {
                return Err(ActionError::Mailbox);
            }
            Ok(state.receipt.clone())
        })
    }

    fn wake_committed(&self, _message_id: Uuid) -> BoxFut<'_, Result<(), ActionError>> {
        Box::pin(async move { Ok(()) })
    }

    fn will_respond<'a>(&'a self, message: &'a CommsMessage) -> BoxFut<'a, bool> {
        Box::pin(async move {
            let mut state = self.state();
            state.respond_checks.push(message.id);
            state.will_respond
        })
    }

    fn operator_conversation<'a>(
        &'a self,
        _channel_name: &'a str,
    ) -> BoxFut<'a, Result<Option<OperatorConversation>, StoreError>> {
        Box::pin(async move { Ok(self.state().operator.clone()) })
    }

    fn message_by_platform_id<'a>(
        &'a self,
        _channel_name: &'a str,
        _platform_message_id: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        Box::pin(async move { Ok(self.state().source.clone()) })
    }

    fn list_attachments(
        &self,
        message_id: Uuid,
    ) -> BoxFut<'_, Result<Vec<StoredAttachment>, StoreError>> {
        Box::pin(async move {
            let mut state = self.state();
            state.attachment_lookups.push(message_id);
            Ok(state.attachments.clone())
        })
    }

    fn complete_operator_message(
        &self,
        _message_id: Uuid,
        _session_id: Uuid,
    ) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(async move { Ok(()) })
    }

    fn send_message<'a>(
        &'a self,
        _channel_name: &'a str,
        content: &'a str,
        session_id: Option<Uuid>,
        _metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        Box::pin(async move {
            self.state().sent.push(Feedback {
                content: content.to_owned(),
                session_id,
            });
            Ok(())
        })
    }
}

// ---- harness ------------------------------------------------------------------------------

struct Harness {
    controller: TelegramActionController,
    comms: Arc<FakeComms>,
}

impl Harness {
    fn new() -> Self {
        let comms = Arc::new(FakeComms::new());
        let controller = TelegramActionController::new(comms.clone(), SYSTEM_SESSION_ID);
        Self { controller, comms }
    }

    fn with_session(session: ActionSession) -> Self {
        let harness = Self::new();
        harness.comms.state().sessions = vec![session];
        harness
    }

    async fn handle(&self, message: &CommsMessage) -> bool {
        match self.controller.handle(CHANNEL, message).await {
            Ok(handled) => handled,
            Err(error) => panic!("handle failed: {error:?}"),
        }
    }
}

fn meta<'a>(delivery: &'a MailboxDelivery, key: &str) -> &'a Value {
    delivery
        .metadata
        .get(key)
        .unwrap_or_else(|| panic!("delivery metadata has no {key}"))
}

// ---- cases --------------------------------------------------------------------------------

#[tokio::test]
async fn test_live_session_inbound_uses_mailbox_without_responder_event() {
    let cases = [
        ("text", json!({"reply_to_message_id": "ordinary-post"})),
        (
            "callback",
            json!({"callback_value": "approved", "callback_session_id": SESSION_ID.to_string()}),
        ),
        ("text", json!({})),
    ];
    for (content_type, metadata) in cases {
        let harness = Harness::with_session(terminal_session("active", None));
        let replies = metadata.get("reply_to_message_id").is_some();
        harness.comms.state().source = replies.then(|| {
            outbound(
                0x99999999_9999_4999_8999_999999999999,
                "Original post",
                None,
            )
        });
        let message = message("answer", content_type, metadata.clone());

        assert!(harness.handle(&message).await, "{content_type} {metadata}");

        let delivery = harness.comms.delivery();
        assert_eq!(delivery.target_session_id, SESSION_ID);
        assert!(delivery.wake);
        assert_eq!(meta(&delivery, "channel"), &json!(CHANNEL));
        assert_eq!(meta(&delivery, "sender"), &json!("42"));
        assert_eq!(
            meta(&delivery, "reply_to_message_id"),
            metadata.get("reply_to_message_id").unwrap_or(&Value::Null)
        );
        let replied = if replies {
            json!("Original post")
        } else {
            Value::Null
        };
        assert_eq!(meta(&delivery, "replied_to_post"), &replied);
        assert_eq!(
            meta(&delivery, "callback_data"),
            metadata.get("callback_value").unwrap_or(&Value::Null)
        );
        assert!(harness.comms.sent().is_empty(), "no feedback");
    }
}

/// Python carries `#14069` in `message.session_id`; the native column is a UUID, so the
/// unresolved reference travels in `callback_session_id` with no `session_id` set.
#[tokio::test]
async fn test_button_tap_addressed_by_hash_ref_reaches_the_live_session() {
    let harness = Harness::with_session(terminal_session("active", None));
    harness.comms.state().resolved = Some(SESSION_ID);
    let message = message_for(
        "ship",
        "callback",
        json!({
            "callback_value": "ship",
            "callback_session_id": "#14069",
            "callback_project_id": PROJECT_ID.to_string(),
        }),
        None,
    );

    assert!(harness.handle(&message).await);

    assert_eq!(
        harness.comms.state().resolve_calls,
        vec![("#14069".to_owned(), Some(PROJECT_ID))]
    );
    let delivery = harness.comms.delivery();
    assert_eq!(delivery.target_session_id, SESSION_ID);
    assert_eq!(delivery.content, "ship");
}

#[tokio::test]
async fn test_inbound_attachment_reaches_the_live_session_with_its_file() {
    let cases = [
        ("notes.txt", "text/plain", "document"),
        ("photo.jpg", "image/jpeg", "photo"),
    ];
    for (filename, content_type, media_type) in cases {
        let harness = Harness::with_session(terminal_session("active", None));
        harness.comms.state().attachments = vec![StoredAttachment {
            filename: filename.to_owned(),
            content_type: content_type.to_owned(),
            local_path: Some(format!("/files/{filename}")),
        }];
        let message = message(
            "see this",
            "attachment",
            json!({"telegram_attachment": {"file_id": "file-1", "media_type": media_type}}),
        );

        assert!(harness.handle(&message).await, "{media_type}");

        assert_eq!(harness.comms.state().attachment_lookups, vec![message.id]);
        let delivery = harness.comms.delivery();
        assert_eq!(delivery.target_session_id, SESSION_ID);
        assert_eq!(delivery.content, "see this");
        assert_eq!(
            meta(&delivery, "attachments"),
            &json!([{
                "filename": filename,
                "content_type": content_type,
                "local_path": format!("/files/{filename}"),
            }])
        );
    }
}

/// Python's `source="comms"` session is not a terminal session.
#[tokio::test]
async fn test_comms_session_inbound_remains_for_responder() {
    let harness = Harness::with_session(ActionSession {
        terminal: false,
        ..terminal_session("active", None)
    });

    assert!(!harness.handle(&text("plain")).await);
    assert!(harness.comms.deliveries().is_empty(), "no mailbox send");
}

#[tokio::test]
async fn test_attached_dm_queued_wake_does_not_send_operator_notice() {
    let reasons = [
        "debounced",
        "composer_occupied",
        "composer_unconfirmed",
        "paused",
        "awaiting_approval",
    ];
    for reason in reasons {
        let harness = Harness::with_session(terminal_session("paused", Some(7)));
        harness.comms.state().receipt = queued_wake(reason);
        let message = message("Status?", "text", json!({"session_route": "attached"}));

        assert!(harness.handle(&message).await, "{reason}");

        let delivery = harness.comms.delivery();
        assert_eq!(delivery.content, "Status?");
        assert!(delivery.wake);
        assert!(
            harness.comms.sent().is_empty(),
            "no operator notice for {reason}"
        );
    }
}

#[tokio::test]
async fn test_attached_operator_dm_marks_shared_comms_wake_policy() {
    for route in ["attached", "reply", "callback"] {
        let harness = Harness::new();
        harness.comms.state().operator = Some(operator());
        let message = message("Status?", "text", json!({"session_route": route}));

        assert!(harness.handle(&message).await, "{route}");

        assert!(harness.comms.delivery().replace_composer, "{route}");
    }
}

#[tokio::test]
async fn test_active_turn_comms_queue_is_silent() {
    let harness = Harness::new();
    harness.comms.state().receipt = queued_wake("session_active");

    assert!(harness.handle(&text("Status?")).await);
    assert!(harness.comms.sent().is_empty(), "no feedback");
}

#[tokio::test]
async fn test_other_sender_or_attachment_cannot_request_composer_replacement() {
    for field in ["identity_id", "session_id", "conversation_id"] {
        let harness = Harness::new();
        let mut conversation = operator();
        match field {
            "identity_id" => conversation.identity_id = Some(OTHER_ID),
            "session_id" => conversation.session_id = Some(OTHER_ID),
            _ => conversation.conversation_id = "another-recipient".to_owned(),
        }
        harness.comms.state().operator = Some(conversation);

        assert!(harness.handle(&text("Status?")).await, "{field}");

        assert!(!harness.comms.delivery().replace_composer, "{field}");
    }
}

/// A message aimed at one session never silently reaches the responder instead (#23292).
#[tokio::test]
async fn test_explicit_route_to_an_expired_session_says_so_instead_of_the_responder() {
    for route in ["reply", "attached", "callback"] {
        let harness = Harness::with_session(terminal_session("expired", Some(7)));
        harness.comms.state().will_respond = true;
        let message = message("still there?", "text", json!({"session_route": route}));

        assert!(harness.handle(&message).await, "{route}");

        let feedback = harness.comms.feedback();
        assert_eq!(feedback.content, EXPIRED_REPLY);
        assert_eq!(feedback.session_id, None);
        assert!(harness.comms.deliveries().is_empty(), "no mailbox send");
    }
}

#[tokio::test]
async fn test_identity_route_to_an_expired_session_falls_through_to_the_responder() {
    let harness = Harness::with_session(terminal_session("expired", Some(7)));
    harness.comms.state().will_respond = true;

    assert!(!harness.handle(&text("hello")).await);

    assert!(harness.comms.sent().is_empty(), "no feedback");
    assert!(harness.comms.deliveries().is_empty(), "no mailbox send");
}

#[tokio::test]
async fn test_identity_route_to_an_expired_session_says_so_when_no_responder_turn_runs() {
    let harness = Harness::with_session(terminal_session("expired", Some(7)));
    harness.comms.state().will_respond = false;
    let message = text("hello");

    assert!(harness.handle(&message).await);

    assert_eq!(harness.comms.state().respond_checks, vec![message.id]);
    assert_eq!(harness.comms.feedback().content, EXPIRED_REPLY);
    assert!(harness.comms.deliveries().is_empty(), "no mailbox send");
}

#[tokio::test]
async fn test_reaction_on_an_expired_session_gets_no_reply() {
    let harness = Harness::with_session(terminal_session("expired", Some(7)));
    harness.comms.state().will_respond = false;
    let message = message("👍", "reaction", json!({"session_route": "reply"}));

    assert!(!harness.handle(&message).await);

    assert!(harness.comms.sent().is_empty(), "no feedback");
    assert!(harness.comms.deliveries().is_empty(), "no mailbox send");
}

#[tokio::test]
async fn test_mailbox_failure_cannot_start_responder_turn() {
    let harness = Harness::with_session(terminal_session("active", None));
    harness.comms.state().mailbox_failure = true;

    assert!(harness.handle(&text("reply")).await);

    let feedback = harness.comms.feedback();
    assert!(
        feedback.content.contains("send your message again"),
        "delivery failure feedback"
    );
}

// ---- witnesses ----------------------------------------------------------------------------
//
// Native witnesses beyond the Python oracle's inbound cases. They pin behavior the 13 ported
// cases do not read: the agent-menu pass-through, the decision-answer wake, the durable
// operator path and the feedback reply destination. `RecordingComms` wraps the harness fake
// unchanged and records the calls it does not keep.

/// Delegates to `FakeComms`, and records wakes, operator-message completions and feedback
/// metadata.
struct RecordingComms {
    inner: Arc<FakeComms>,
    wake_failure: bool,
    wakes: Mutex<Vec<Uuid>>,
    completions: Mutex<Vec<(Uuid, Uuid)>>,
    feedback_metadata: Mutex<Vec<Map<String, Value>>>,
}

impl ActionComms for RecordingComms {
    fn channel_by_name<'a>(
        &'a self,
        name: &'a str,
    ) -> BoxFut<'a, Result<Option<ChannelConfig>, StoreError>> {
        self.inner.channel_by_name(name)
    }

    fn resolve_session_reference<'a>(
        &'a self,
        reference: &'a str,
        project_id: Option<Uuid>,
    ) -> BoxFut<'a, Result<Option<Uuid>, StoreError>> {
        self.inner.resolve_session_reference(reference, project_id)
    }

    fn session(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<ActionSession>, StoreError>> {
        self.inner.session(session_id)
    }

    fn mailbox_send(
        &self,
        delivery: MailboxDelivery,
    ) -> BoxFut<'_, Result<MailboxReceipt, ActionError>> {
        self.inner.mailbox_send(delivery)
    }

    fn wake_committed(&self, message_id: Uuid) -> BoxFut<'_, Result<(), ActionError>> {
        Box::pin(async move {
            lock(&self.wakes).push(message_id);
            if self.wake_failure {
                return Err(ActionError::Mailbox);
            }
            Ok(())
        })
    }

    fn will_respond<'a>(&'a self, message: &'a CommsMessage) -> BoxFut<'a, bool> {
        self.inner.will_respond(message)
    }

    fn operator_conversation<'a>(
        &'a self,
        channel_name: &'a str,
    ) -> BoxFut<'a, Result<Option<OperatorConversation>, StoreError>> {
        self.inner.operator_conversation(channel_name)
    }

    fn message_by_platform_id<'a>(
        &'a self,
        channel_name: &'a str,
        platform_message_id: &'a str,
    ) -> BoxFut<'a, Result<Option<CommsMessage>, StoreError>> {
        self.inner
            .message_by_platform_id(channel_name, platform_message_id)
    }

    fn list_attachments(
        &self,
        message_id: Uuid,
    ) -> BoxFut<'_, Result<Vec<StoredAttachment>, StoreError>> {
        self.inner.list_attachments(message_id)
    }

    fn complete_operator_message(
        &self,
        message_id: Uuid,
        session_id: Uuid,
    ) -> BoxFut<'_, Result<(), StoreError>> {
        Box::pin(async move {
            lock(&self.completions).push((message_id, session_id));
            Ok(())
        })
    }

    fn send_message<'a>(
        &'a self,
        channel_name: &'a str,
        content: &'a str,
        session_id: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), AdapterError>> {
        lock(&self.feedback_metadata).push(metadata.clone());
        self.inner
            .send_message(channel_name, content, session_id, metadata)
    }
}

struct Witness {
    controller: TelegramActionController,
    comms: Arc<RecordingComms>,
}

impl Witness {
    fn new(session: ActionSession, wake_failure: bool) -> Self {
        let inner = Arc::new(FakeComms::new());
        inner.state().sessions = vec![session];
        let comms = Arc::new(RecordingComms {
            inner,
            wake_failure,
            wakes: Mutex::new(Vec::new()),
            completions: Mutex::new(Vec::new()),
            feedback_metadata: Mutex::new(Vec::new()),
        });
        let controller = TelegramActionController::new(comms.clone(), SYSTEM_SESSION_ID);
        Self { controller, comms }
    }

    fn live() -> Self {
        Self::new(terminal_session("active", None), false)
    }

    fn fake(&self) -> MutexGuard<'_, CommsState> {
        self.comms.inner.state()
    }

    async fn handle(&self, message: &CommsMessage) -> bool {
        match self.controller.handle(CHANNEL, message).await {
            Ok(handled) => handled,
            Err(error) => panic!("handle failed: {error:?}"),
        }
    }

    fn wakes(&self) -> Vec<Uuid> {
        lock(&self.comms.wakes).clone()
    }

    fn completions(&self) -> Vec<(Uuid, Uuid)> {
        lock(&self.comms.completions).clone()
    }

    fn feedback_metadata(&self) -> Vec<Map<String, Value>> {
        lock(&self.comms.feedback_metadata).clone()
    }

    /// Nothing was delivered, sent, resolved, asked of the responder or woken.
    fn assert_untouched(&self, case: &str) {
        let state = self.fake();
        assert!(state.deliveries.is_empty(), "no mailbox send: {case}");
        assert!(state.sent.is_empty(), "no feedback: {case}");
        assert!(
            state.resolve_calls.is_empty(),
            "no session resolution: {case}"
        );
        assert!(
            state.respond_checks.is_empty(),
            "no responder check: {case}"
        );
        drop(state);
        assert!(self.wakes().is_empty(), "no wake: {case}");
        assert!(self.completions().is_empty(), "no completion: {case}");
    }
}

fn as_map(value: Value) -> Map<String, Value> {
    value.as_object().expect("metadata object").clone()
}

// ---- witness cases ------------------------------------------------------------------------

/// The agent menu belongs to a later port: its callback and the `/agent` command are left
/// unhandled with no side effect, even when the message names a live session.
#[tokio::test]
async fn witness_agent_menu_passes_through_without_side_effects() {
    let cases = [
        message(
            "agents",
            "callback",
            json!({
                "callback_action": "agent_target",
                "callback_value": "page:2",
                "callback_session_id": SESSION_ID.to_string(),
            }),
        ),
        text("/agent"),
        text("  /Agent@gobby_bot more"),
    ];
    for message in cases {
        let witness = Witness::live();
        let case = format!("{} {}", message.content_type, message.content);

        assert!(!witness.handle(&message).await, "{case}");

        witness.assert_untouched(&case);
    }
}

/// A decision answer accepted for the mailbox only needs its committed row woken, best
/// effort; a responder answer is the responder's. Neither is delivered again.
#[tokio::test]
async fn witness_answer_delivery_wakes_the_committed_row_only() {
    for wake_failure in [false, true] {
        let witness = Witness::new(terminal_session("active", None), wake_failure);
        let message = message("Yes", "text", json!({"answer_delivery": "mailbox"}));

        assert!(
            !witness.handle(&message).await,
            "wake failure {wake_failure}"
        );

        assert_eq!(witness.wakes(), vec![message.id]);
        let state = witness.fake();
        assert!(state.deliveries.is_empty(), "no second mailbox send");
        assert!(state.sent.is_empty(), "no feedback");
    }

    let witness = Witness::live();
    let message = message("Yes", "text", json!({"answer_delivery": "responder"}));

    assert!(!witness.handle(&message).await);

    witness.assert_untouched("responder answer");
}

/// A durable operator message carries its own id into the mailbox and is completed once
/// delivered; a failed delivery stays pending for the retry and asks nothing of the operator.
#[tokio::test]
async fn witness_operator_pending_delivery_is_durable() {
    let witness = Witness::live();
    let message = message("deploy", "text", json!({"operator_pending": true}));

    assert!(witness.handle(&message).await);

    let delivery = witness.comms.inner.delivery();
    assert_eq!(delivery.message_id, Some(message.id));
    assert_eq!(delivery.from_session_id, SYSTEM_SESSION_ID);
    assert_eq!(delivery.message_type, "telegram_message");
    assert!(delivery.preserve_content);
    assert_eq!(witness.completions(), vec![(message.id, SESSION_ID)]);
    assert!(witness.fake().sent.is_empty(), "no feedback");

    let witness = Witness::live();

    assert!(witness.handle(&text("deploy")).await);

    assert_eq!(witness.comms.inner.delivery().message_id, None);
    assert!(
        witness.completions().is_empty(),
        "only durable input completes"
    );

    let witness = Witness::live();
    witness.fake().mailbox_failure = true;

    assert!(witness.handle(&message).await);

    assert_eq!(witness.comms.inner.deliveries().len(), 1, "one attempt");
    assert!(
        witness.completions().is_empty(),
        "failed delivery stays pending"
    );
    assert!(witness.fake().sent.is_empty(), "no resend request");
}

/// Feedback answers in the inbound chat and its forum topic, tied to no session.
#[tokio::test]
async fn witness_feedback_replies_in_the_inbound_chat_and_topic() {
    let witness = Witness::new(terminal_session("expired", Some(7)), false);
    let message = message(
        "still there?",
        "text",
        json!({"session_route": "reply", "message_thread_id": 17}),
    );

    assert!(witness.handle(&message).await);

    assert_eq!(witness.comms.inner.feedback().session_id, None);
    assert_eq!(
        witness.feedback_metadata(),
        vec![as_map(
            json!({"platform_destination": "chat-1", "thread_id": "17"})
        )]
    );

    let witness = Witness::live();
    witness.fake().mailbox_failure = true;

    assert!(witness.handle(&text("reply")).await);

    assert_eq!(
        witness.feedback_metadata(),
        vec![as_map(json!({"platform_destination": "chat-1"}))]
    );
}
