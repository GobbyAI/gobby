//! One chat turn's reply, content and typing indicator (#27280 pair D). The expected texts are
//! those of `tests/communications/test_chat_transport.py`, `test_completed_replies.py` and
//! `src/gobby/communications/chat_backend.py`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use gobby_comms::model::{ChannelConfig, CommsMessage, Direction};
use gobby_comms::responder::{PlatformError, ResponderContext};
use gobby_comms::store::{self, MessageQuery, StoreError};
use gobby_core::family::websocket::{WsFrame, WsSendRefused, WsSender};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_daemon::comms_activation::chat_backend::{ChatComms, turn_content, while_typing};
use gobby_daemon::comms_activation::chat_transport::{ChatReplyTransport, GROUP_ERROR};
use serde_json::{Map, Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use super::approvals::chatting;
use super::channel;
use super::questions::poll;
use super::telegram_channel;

const SESSION: Uuid = Uuid::from_u128(0x5e55);
const NEW_SESSION: Uuid = Uuid::from_u128(0x5e56);
const CHAT: &str = "-1004200";
const PRIVATE: &str = "4200";
const THREAD: &str = "7";
const RAW_ERROR: &str = "Blocked by rule: see /private/notes";

/// Records what one turn sends and shows.
#[derive(Default)]
pub(super) struct Comms {
    /// The attached destination; `Err` is a failed lookup.
    attached: Mutex<Option<Result<String, ()>>>,
    looked_up: Mutex<Vec<(Uuid, Uuid)>>,
    sent: Mutex<Vec<Value>>,
    /// Every reply is recorded and then fails.
    sending_fails: bool,
    typed: Mutex<Vec<Instant>>,
    /// The typing call that fails, counted from 1.
    typing_fails_at: Option<usize>,
    typing_hangs: bool,
    messages: Vec<CommsMessage>,
    /// Reads the hub's rows in place of `messages`.
    hub: Option<Arc<Pool>>,
    queries: Mutex<Vec<MessageQuery>>,
}

impl Comms {
    fn with(messages: Vec<CommsMessage>) -> Self {
        Self {
            messages,
            ..Self::default()
        }
    }

    fn attach(&self, destination: &str) {
        *self.attached.lock().unwrap() = Some(Ok(destination.to_owned()));
    }

    fn sent(&self) -> Vec<Value> {
        self.sent.lock().unwrap().clone()
    }

    pub(super) fn texts(&self) -> Vec<String> {
        let sent = self.sent();
        let text = |sent: &Value| sent["content"].as_str().unwrap_or_default().to_owned();
        sent.iter().map(text).collect()
    }

    /// The seconds after `start` at which the bot was shown typing.
    pub(super) fn typed_at(&self, start: Instant) -> Vec<u64> {
        let typed = self.typed.lock().unwrap();
        typed.iter().map(|at| (*at - start).as_secs()).collect()
    }
}

impl ChatComms for Comms {
    fn attached_destination(
        &self,
        channel_id: Uuid,
        session_id: Uuid,
    ) -> BoxFut<'_, Result<Option<String>, StoreError>> {
        Box::pin(async move {
            let mut looked_up = self.looked_up.lock().unwrap();
            looked_up.push((channel_id, session_id));
            match &*self.attached.lock().unwrap() {
                None => Ok(None),
                Some(Ok(destination)) => Ok(Some(destination.clone())),
                Some(Err(())) => Err(StoreError::Direction),
            }
        })
    }

    fn send_reply<'a>(
        &'a self,
        channel: &'a ChannelConfig,
        content: &'a str,
        session_id: Option<Uuid>,
        metadata: Map<String, Value>,
    ) -> BoxFut<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            self.sent.lock().unwrap().push(json!({
                "channel": channel.name,
                "content": content,
                "session": session_id,
                "metadata": metadata,
            }));
            if self.sending_fails {
                return Err(PlatformError);
            }
            Ok(())
        })
    }

    fn send_typing<'a>(&'a self, _: &'a ResponderContext) -> BoxFut<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            let count = {
                let mut typed = self.typed.lock().unwrap();
                typed.push(Instant::now());
                typed.len()
            };
            if self.typing_hangs {
                std::future::pending::<()>().await;
            }
            if self.typing_fails_at == Some(count) {
                return Err(PlatformError);
            }
            Ok(())
        })
    }

    fn list_messages(
        &self,
        query: MessageQuery,
    ) -> BoxFut<'_, Result<Vec<CommsMessage>, StoreError>> {
        Box::pin(async move {
            self.queries.lock().unwrap().push(query);
            if let Some(pool) = &self.hub {
                return store::list_messages(pool, &query).await;
            }
            let selected = self.messages.iter().filter(|row| {
                query.channel_id.is_none_or(|id| row.channel_id == id)
                    && query.session_id.is_none_or(|id| row.session_id == Some(id))
                    && query.direction.is_none_or(|way| row.direction == way)
            });
            let limit = usize::try_from(query.limit).unwrap();
            Ok(selected.take(limit).cloned().collect())
        })
    }
}

/// Where a turn's message was written.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Place {
    Private,
    Group,
    Topic,
}

impl Place {
    fn chat(self) -> &'static str {
        if self == Self::Private { PRIVATE } else { CHAT }
    }

    fn thread(self) -> Option<String> {
        (self == Self::Topic).then(|| THREAD.to_owned())
    }

    /// The name a session is attached under.
    fn destination(self) -> &'static str {
        match self {
            Self::Private => "dm:4200",
            Self::Group => "group:-1004200",
            Self::Topic => "topic:-1004200:7",
        }
    }
}

fn telegram() -> ChannelConfig {
    let mut channel = channel("chat-replies");
    channel.id = Uuid::from_u128(0xc4a7);
    channel
}

/// A stored message in `place`; `speaker` names a passive message's writer.
fn row(place: Place, content: &str, speaker: Option<&str>) -> CommsMessage {
    let mut metadata = json!({
        "platform_channel_id": place.chat(),
        "passive_context": speaker.is_some(),
    });
    if let Some(speaker) = speaker {
        metadata["external_username"] = json!(speaker);
    }
    CommsMessage {
        id: Uuid::new_v4(),
        channel_id: telegram().id,
        direction: Direction::Inbound,
        content: content.into(),
        created_at: Utc::now(),
        identity_id: None,
        content_type: "text".into(),
        platform_message_id: None,
        platform_thread_id: place.thread(),
        session_id: Some(SESSION),
        status: "received".into(),
        error: None,
        metadata_json: metadata,
    }
}

/// A message that `session` sent to `chat`.
fn sent_by(session: Uuid, chat: &str) -> CommsMessage {
    CommsMessage {
        direction: Direction::Outbound,
        session_id: Some(session),
        status: "sent".into(),
        metadata_json: json!({"platform_destination": chat}),
        ..row(Place::Private, "sent earlier", None)
    }
}

fn context_of(channel: ChannelConfig, message: CommsMessage, place: Place) -> ResponderContext {
    ResponderContext {
        channel,
        message,
        conversation_id: place.chat().into(),
        sender_id: "4200".into(),
        is_group: place != Place::Private,
        responder_config: Map::new(),
    }
}

pub(super) fn context(place: Place, content: &str) -> ResponderContext {
    context_of(telegram(), row(place, content, None), place)
}

fn chunk(content: &str) -> Value {
    json!({"type": "chat_stream", "content": content, "done": false})
}

fn done() -> Value {
    json!({"type": "chat_stream", "content": "", "done": true})
}

fn error() -> Value {
    json!({"type": "error", "code": "ERROR", "message": RAW_ERROR, "request_id": "r"})
}

/// Gives the frames of one turn to a new transport, and says how the last one ended.
async fn turn(comms: &Arc<Comms>, place: Place, frames: &[Value]) -> Result<(), WsSendRefused> {
    let transport = ChatReplyTransport::new(comms.clone(), context(place, "hi"));
    let mut last = Ok(());
    for frame in frames {
        last = transport.send(WsFrame::Text(frame.to_string())).await;
    }
    last
}

fn reply(place: Place, content: &str, session: Uuid) -> Value {
    let mut metadata = json!({"platform_destination": place.chat()});
    if let Some(thread) = place.thread() {
        metadata["thread_id"] = json!(thread);
    }
    json!({
        "channel": "chat-replies",
        "content": content,
        "session": session,
        "metadata": metadata,
    })
}

#[tokio::test]
async fn a_reply_goes_out_once_at_the_done_frame() {
    for place in [Place::Private, Place::Group, Place::Topic] {
        let comms = Arc::new(Comms::default());
        let transport = ChatReplyTransport::new(comms.clone(), context(place, "hi"));
        let send = |frame: Value| transport.send(WsFrame::Text(frame.to_string()));
        for text in ["Hello", " world"] {
            assert_eq!(send(chunk(text)).await, Ok(()));
        }
        assert_eq!(comms.sent(), [] as [Value; 0], "nothing before the end");
        assert_eq!(send(done()).await, Ok(()));
        let expected = [reply(place, "Hello world", SESSION)];
        assert_eq!(comms.sent(), expected, "{place:?}");
        for frame in [done(), chunk("late"), done()] {
            assert_eq!(send(frame).await, Ok(()));
        }
        assert_eq!(comms.sent(), expected, "{place:?} once");
    }
}

const NATIVE_REPLY_CHANNELS: [&str; 5] = ["slack", "discord", "teams", "email", "sms"];

#[tokio::test]
async fn native_channel_turns_deliver_one_reply_or_a_safe_partial_failure() {
    let interrupt = json!({"type": "chat_stream", "done": true, "interrupted": true});
    let approval = json!({"type": "tool_status", "status": "pending_approval"});
    let cases = [
        (vec![chunk("Finished."), done()], Some("Finished."), false),
        (
            vec![chunk("Partial."), error(), done()],
            Some("Partial."),
            true,
        ),
        (vec![error(), done()], None, true),
        (
            vec![chunk("Partial."), interrupt.clone(), error()],
            None,
            false,
        ),
        (vec![approval, interrupt, error()], None, false),
    ];

    for kind in NATIVE_REPLY_CHANNELS {
        for (frames, text, failed) in &cases {
            let comms = Arc::new(Comms::default());
            let mut context = context(Place::Private, "hi");
            context.channel.channel_type = kind.into();
            let transport = ChatReplyTransport::new(comms.clone(), context);
            for frame in frames {
                assert_eq!(
                    transport.send(WsFrame::Text(frame.to_string())).await,
                    Ok(())
                );
            }

            let sent = comms.sent();
            if text.is_none() && !*failed {
                assert!(sent.is_empty(), "{kind} interrupted reply: {sent:?}");
                continue;
            }
            assert_eq!(sent.len(), 1, "{kind}: {frames:?}");
            assert_eq!(
                sent[0]["metadata"]["platform_destination"], PRIVATE,
                "{kind}"
            );
            let actual = sent[0]["content"].as_str().unwrap();
            if *failed {
                assert!(actual.contains(GROUP_ERROR), "{kind}: {actual}");
                assert!(!actual.contains(RAW_ERROR), "{kind}: {actual}");
                if let Some(partial) = text {
                    assert_eq!(actual.matches(*partial).count(), 1, "{kind}: {actual}");
                }
            } else {
                assert_eq!(Some(actual), *text, "{kind}");
            }
        }
    }
}

#[tokio::test]
async fn email_reply_threads_the_first_message_and_keeps_existing_threads() {
    let root = "root@example.test";
    for (message_id, incoming_thread) in [
        (root, None),
        ("later@example.test", Some("<root@example.test>")),
    ] {
        let comms = Arc::new(Comms::default());
        let mut context = context(Place::Private, "hi");
        context.channel.channel_type = "email".into();
        context.conversation_id = "sender@example.test".into();
        context.message.platform_message_id = Some(message_id.into());
        context.message.platform_thread_id = incoming_thread.map(str::to_owned);
        let transport = ChatReplyTransport::new(comms.clone(), context);
        for frame in [chunk("Reply."), done()] {
            assert_eq!(
                transport.send(WsFrame::Text(frame.to_string())).await,
                Ok(())
            );
        }
        let sent = comms.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["metadata"]["thread_id"], "<root@example.test>");
    }
}

#[tokio::test]
async fn text_before_a_tool_call_is_not_part_of_the_reply() {
    let comms = Arc::new(Comms::default());
    let tool = json!({"type": "tool_status", "tool_name": "t", "status": "calling"});
    let frames = [chunk("Checking."), tool, chunk("The answer."), done()];
    assert_eq!(turn(&comms, Place::Private, &frames).await, Ok(()));
    assert_eq!(comms.texts(), ["The answer."]);
}

#[tokio::test]
async fn an_unfinished_reply_is_not_sent() {
    let comms = Arc::new(Comms::default());
    let interrupted = json!({"type": "chat_stream", "done": true, "interrupted": true});
    for frames in [
        vec![chunk("This")],
        vec![chunk("This"), interrupted.clone()],
        vec![chunk("This"), interrupted, chunk("late"), done()],
    ] {
        assert_eq!(turn(&comms, Place::Private, &frames).await, Ok(()));
        assert_eq!(comms.texts(), [] as [&str; 0]);
    }
    let finished = [chunk("This"), done()];
    assert_eq!(turn(&comms, Place::Private, &finished).await, Ok(()));
    assert_eq!(comms.texts(), ["This"]);
}

/// Nothing shows that a turn waits for an approval, which only the web chat can give. A turn
/// that ends after such a wait with nothing to say tells the sender so once.
#[tokio::test]
async fn a_wait_for_approval_is_not_shown_and_never_ends_in_silence() {
    const SECRET: &str = "synthetic-tool-argument";
    let tool = json!({
        "type": "tool_status", "status": "pending_approval", "tool_call_id": "c",
        "tool_name": "t", "arguments": {"key": SECRET},
    });
    let plan = json!({
        "type": "plan_pending_approval", "conversation_id": "c", "plan_content": SECRET,
    });
    let interrupted = json!({"type": "chat_stream", "done": true, "interrupted": true});
    for place in [Place::Private, Place::Group, Place::Topic] {
        for pending in [&tool, &plan] {
            let comms = Arc::new(Comms::default());
            let waiting = [chunk("Checking."), pending.clone()];
            assert_eq!(turn(&comms, place, &waiting).await, Ok(()));
            assert_eq!(comms.sent(), [] as [Value; 0], "{place:?}: {pending}");

            let answered = [pending.clone(), chunk("The answer."), done()];
            assert_eq!(turn(&comms, place, &answered).await, Ok(()));
            assert_eq!(comms.texts(), ["The answer."], "{place:?}: {pending}");

            for end in [interrupted.clone(), done()] {
                let comms = Arc::new(Comms::default());
                let frames = [pending.clone(), end, done()];
                assert_eq!(turn(&comms, place, &frames).await, Ok(()));
                assert_eq!(comms.texts(), [GROUP_ERROR], "{place:?}: {pending}");
            }
        }
    }
}

#[tokio::test]
async fn the_reply_belongs_to_the_session_the_turn_names() {
    let comms = Arc::new(Comms::default());
    let info = json!({"type": "session_info", "db_session_id": NEW_SESSION});
    let frames = [info, chunk("Hi"), done()];
    assert_eq!(turn(&comms, Place::Private, &frames).await, Ok(()));
    assert_eq!(comms.sent(), [reply(Place::Private, "Hi", NEW_SESSION)]);
    let asked = comms.looked_up.lock().unwrap().clone();
    assert_eq!(asked, [(telegram().id, NEW_SESSION)]);
}

#[tokio::test]
async fn a_blank_reply_is_not_sent() {
    let comms = Arc::new(Comms::default());
    for frames in [vec![done()], vec![chunk(" \n"), done()]] {
        assert_eq!(turn(&comms, Place::Private, &frames).await, Ok(()));
        assert_eq!(comms.texts(), [] as [&str; 0]);
    }
    // The text itself keeps its blank lines.
    let frames = [chunk("\n\nHi"), done()];
    assert_eq!(turn(&comms, Place::Private, &frames).await, Ok(()));
    assert_eq!(comms.texts(), ["\n\nHi"]);
}

/// A session attached to the conversation is mirrored there, so the turn sends nothing itself.
#[tokio::test]
async fn an_attached_sessions_reply_is_left_to_the_mirror() {
    let places = [Place::Private, Place::Group, Place::Topic];
    for place in places {
        for attached in places {
            let comms = Arc::new(Comms::default());
            comms.attach(attached.destination());
            assert_eq!(turn(&comms, place, &[chunk("Hi"), done()]).await, Ok(()));
            let expected = usize::from(place != attached);
            assert_eq!(comms.sent().len(), expected, "{place:?} in {attached:?}");
        }
    }
}

/// The attachment at the end of the turn counts, so the reply is there exactly once.
#[tokio::test]
async fn an_attachment_made_or_ended_during_the_turn_decides() {
    for attached_at_start in [false, true] {
        let comms = Arc::new(Comms::default());
        if attached_at_start {
            comms.attach(Place::Private.destination());
        }
        let transport = ChatReplyTransport::new(comms.clone(), context(Place::Private, "hi"));
        let send = |frame: Value| transport.send(WsFrame::Text(frame.to_string()));
        assert_eq!(send(chunk("Hi")).await, Ok(()));
        *comms.attached.lock().unwrap() =
            (!attached_at_start).then(|| Ok(Place::Private.destination().to_owned()));
        assert_eq!(send(done()).await, Ok(()));
        assert_eq!(comms.sent().len(), usize::from(attached_at_start));
    }
}

#[tokio::test]
async fn a_failed_attachment_lookup_sends_nothing_and_fails_the_turn() {
    let comms = Arc::new(Comms::default());
    *comms.attached.lock().unwrap() = Some(Err(()));
    let frames = [chunk("Hi"), done()];
    assert_eq!(
        turn(&comms, Place::Private, &frames).await,
        Err(WsSendRefused)
    );
    assert_eq!(comms.sent(), [] as [Value; 0]);
}

/// The failed message can have reached the chat, so nothing follows it.
#[tokio::test]
async fn a_failed_send_ends_the_turn_and_is_not_repeated() {
    for (last, text) in [(done(), "Hi"), (error(), RAW_ERROR)] {
        let comms = Arc::new(Comms {
            sending_fails: true,
            ..Comms::default()
        });
        let transport = ChatReplyTransport::new(comms.clone(), context(Place::Private, "hi"));
        let send = |frame: Value| transport.send(WsFrame::Text(frame.to_string()));
        assert_eq!(send(chunk("Hi")).await, Ok(()));
        assert_eq!(send(last).await, Err(WsSendRefused));
        for late in [error(), chunk("late"), done()] {
            let _ = send(late).await;
        }
        assert_eq!(comms.sent(), [reply(Place::Private, text, SESSION)]);
    }
}

/// No mirror carries an error, so an attached session's is sent too.
#[tokio::test]
async fn an_error_is_told_once_and_its_text_only_in_private() {
    for place in [Place::Private, Place::Group, Place::Topic] {
        for attached in [false, true] {
            let comms = Arc::new(Comms::default());
            if attached {
                comms.attach(place.destination());
            }
            let frames = [chunk("Hal"), error(), error(), chunk("late"), done()];
            assert_eq!(turn(&comms, place, &frames).await, Ok(()));
            let private = place == Place::Private;
            let text = if private { RAW_ERROR } else { GROUP_ERROR };
            assert_eq!(comms.sent(), [reply(place, text, SESSION)], "{place:?}");
        }
    }
}

/// The kinds of provider failure by code, with Python's texts (`_classify_chat_error`).
pub(super) const PROVIDER_FAILURES: [(&str, &str); 4] = [
    (
        "RATE_LIMITED",
        "Rate limited by Claude API. Please wait and try again.",
    ),
    ("AUTH_ERROR", "Authentication error with Claude API."),
    ("TIMEOUT", "Request timed out. Please try again."),
    (
        "CONNECTION_ERROR",
        "Connection to Claude API failed. Please try again.",
    ),
];

/// A group is told the kind by its code and never sees the message beside it.
#[tokio::test]
async fn a_provider_failure_is_named_by_its_kind_in_every_chat() {
    for (code, text) in PROVIDER_FAILURES {
        for place in [Place::Private, Place::Group, Place::Topic] {
            let private = place == Place::Private;
            let message = if private { text } else { RAW_ERROR };
            let failure = json!({"type": "error", "code": code, "message": message});
            let comms = Arc::new(Comms::default());
            let frames = [chunk("Hal"), failure, done()];
            assert_eq!(turn(&comms, place, &frames).await, Ok(()));
            assert_eq!(comms.sent(), [reply(place, text, SESSION)], "{place:?}");
        }
    }
}

#[tokio::test]
async fn an_error_after_the_end_of_a_turn_is_not_told() {
    let interrupted = json!({"type": "chat_stream", "done": true, "interrupted": true});
    for (end, texts) in [(done(), vec!["Hi"]), (interrupted, vec![])] {
        let comms = Arc::new(Comms::default());
        let frames = [chunk("Hi"), end, error()];
        assert_eq!(turn(&comms, Place::Private, &frames).await, Ok(()));
        assert_eq!(comms.texts(), texts);
    }
}

fn with_passive(lines: &str, wake: &str) -> String {
    format!(
        "Recent passive group context (oldest to newest):\n{lines}\n\n\
         Current wake message:\n{wake}"
    )
}

#[tokio::test]
async fn a_group_turn_gets_the_passive_messages_since_the_last_wake() -> Result<()> {
    for place in [Place::Group, Place::Topic] {
        let context = context(place, "@gobby_bot what did I miss?");
        let mut unnamed = row(place, " Rollback is ready. ", Some("x"));
        unnamed.metadata_json["external_username"] = Value::Null;
        unnamed.metadata_json["external_user_id"] = json!(4999);
        let comms = Comms::with(vec![
            context.message.clone(),
            unnamed,
            row(place, "  ", Some("carol")),
            row(place, "Smoke tests are green.", Some("bob")),
            row(place, "The deploy finished.", Some("alice")),
            row(place, "@gobby_bot earlier question", None),
            row(place, "Before the last wake.", Some("alice")),
        ]);
        let lines = "- alice: The deploy finished.\n- bob: Smoke tests are green.\n\
                     - 4999: Rollback is ready.";
        assert_eq!(
            turn_content(&comms, &context).await?,
            with_passive(lines, "@gobby_bot what did I miss?"),
            "{place:?}"
        );
    }
    // A private chat has no passive messages.
    let context = context(Place::Private, "hi");
    let passive = row(Place::Private, "not for the agent", Some("alice"));
    let comms = Comms::with(vec![context.message.clone(), passive]);
    assert_eq!(turn_content(&comms, &context).await?, "hi");
    Ok(())
}

/// Even when they carry the same session.
#[tokio::test]
async fn passive_messages_of_another_conversation_are_left_out() -> Result<()> {
    let mut elsewhere = row(Place::Group, "another group", Some("eve"));
    elsewhere.metadata_json["platform_channel_id"] = json!("-1009999");
    let mut other_topic = row(Place::Topic, "another topic", Some("eve"));
    other_topic.platform_thread_id = Some("8".into());
    for (place, other) in [(Place::Group, Place::Topic), (Place::Topic, Place::Group)] {
        let context = context(place, "@gobby_bot hi");
        let comms = Comms::with(vec![
            context.message.clone(),
            elsewhere.clone(),
            other_topic.clone(),
            row(other, "the other place", Some("eve")),
            row(place, "here", Some("alice")),
        ]);
        assert_eq!(
            turn_content(&comms, &context).await?,
            with_passive("- alice: here", "@gobby_bot hi"),
            "{place:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn the_passive_context_is_limited() -> Result<()> {
    let context = context(Place::Group, "wake");
    let content = async |rows: Vec<CommsMessage>| {
        let mut messages = vec![context.message.clone()];
        messages.extend(rows);
        let comms = Comms::with(messages);
        let content = turn_content(&comms, &context).await?;
        let queries = comms.queries.lock().unwrap().clone();
        anyhow::Ok((content, queries))
    };
    let passive = |text: &str| row(Place::Group, text, Some("a"));

    // The newest 20, and no more than 50 rows are read.
    let (got, queries) = content((0..25).map(|n| passive(&n.to_string())).collect()).await?;
    let newest: Vec<String> = (0..20).rev().map(|n| format!("- a: {n}")).collect();
    assert_eq!(got, with_passive(&newest.join("\n"), "wake"));
    let scan = MessageQuery {
        channel_id: Some(telegram().id),
        session_id: Some(SESSION),
        direction: Some(Direction::Inbound),
        limit: 50,
        offset: 0,
    };
    // Which sessions wrote here, among the channel's newest 20 sent messages.
    let writers = MessageQuery {
        channel_id: Some(telegram().id),
        session_id: None,
        direction: Some(Direction::Outbound),
        limit: 20,
        offset: 0,
    };
    assert_eq!(queries, [scan, writers]);

    // Characters are counted, not bytes: the first line is cut at 8,000.
    let (got, _) = content(vec![passive(&"é".repeat(9_000)), passive("older")]).await?;
    let cut = format!("- a: {}", "é".repeat(8_000 - 5));
    assert_eq!(got, with_passive(&cut, "wake"));

    // A later line that does not fit ends the list; nothing older is taken.
    let rows = vec![passive("new"), passive(&"x".repeat(8_000)), passive("old")];
    assert_eq!(content(rows).await?.0, with_passive("- a: new", "wake"));

    // The line break between two lines counts: 7 + 1 + 7,992 fit, one more does not.
    let fits = "x".repeat(7_992 - 5);
    let (got, _) = content(vec![passive("ab"), passive(&fits)]).await?;
    assert_eq!(got, with_passive(&format!("- a: {fits}\n- a: ab"), "wake"));
    let (got, _) = content(vec![passive("ab"), passive(&format!("{fits}x"))]).await?;
    assert_eq!(got, with_passive("- a: ab", "wake"));
    Ok(())
}

/// Before what was written in a group since the last wake, as in Python.
#[tokio::test]
async fn sessions_that_wrote_here_are_named_in_every_chat() -> Result<()> {
    let (first, second, away) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for place in [Place::Private, Place::Group, Place::Topic] {
        let context = context(place, "hi");
        let mut by_channel = sent_by(second, place.chat());
        by_channel.metadata_json = json!({"platform_channel_id": place.chat()});
        let mut nameless = sent_by(first, place.chat());
        nameless.session_id = None;
        let comms = Comms::with(vec![
            context.message.clone(),
            sent_by(first, place.chat()),
            nameless,
            sent_by(away, "777"),
            by_channel,
            sent_by(first, place.chat()),
            row(place, "The deploy finished.", Some("alice")),
        ]);
        let message = if place == Place::Private {
            "hi".to_owned()
        } else {
            with_passive("- alice: The deploy finished.", "hi")
        };
        let expected = format!(
            "Recent outbound messages in this conversation were sent from these sessions \
             (comms_messages.session_id): {first}, {second}\n\n{message}"
        );
        assert_eq!(turn_content(&comms, &context).await?, expected, "{place:?}");
    }
    Ok(())
}

/// Through the native owner: what it does not admit is not stored, so no turn can quote it.
#[tokio::test]
async fn an_unadmitted_sender_is_never_quoted() -> Result<()> {
    let native = chatting().await?;
    let mut channel = telegram_channel("quoted", native.project);
    let group = json!({"allow_from": ["4200", "4999"], "require_mention": true});
    channel
        .config_json
        .insert("groups".into(), json!({CHAT: group}));
    native.rig.seed_channel(&channel).await?;
    native.start(&channel).await?;
    let written = |id: i64, sender: i64, thread: Option<i64>, text: &str| {
        let mut message = json!({
            "message_id": id,
            "chat": {"id": -1_004_200, "type": "supergroup"},
            "from": {"id": sender, "username": format!("user{sender}")},
            "text": text,
        });
        if let Some(thread) = thread {
            message["message_thread_id"] = json!(thread);
            message["is_topic_message"] = json!(true);
        }
        json!({"update_id": id, "message": message})
    };
    for (id, sender, thread, text) in [
        (1, 4999, None, "The deploy finished."),
        (2, 5000, None, "I was never admitted."),
        (3, 4999, Some(8), "Said in another topic."),
        (4, 4200, None, "@fixture_bot what did I miss?"),
    ] {
        let update = written(id, sender, thread, text);
        assert!(poll(&native, &channel, &[update]).await?.0, "update {id}");
    }
    let query = MessageQuery {
        channel_id: Some(channel.id),
        session_id: None,
        direction: Some(Direction::Inbound),
        limit: 10,
        offset: 0,
    };
    let stored = store::list_messages(&native.rig.pool, &query).await?;
    let wake = stored.first().context("the wake")?.clone();
    assert_eq!(wake.content, "@fixture_bot what did I miss?");
    let comms = Comms {
        hub: Some(native.rig.pool.clone()),
        ..Comms::default()
    };
    let context = context_of(channel, wake, Place::Group);
    assert_eq!(
        turn_content(&comms, &context).await?,
        with_passive(
            "- user4999: The deploy finished.",
            "@fixture_bot what did I miss?"
        )
    );
    native.rig.activation.runtime().stop().await;
    Ok(())
}

const LONG_AFTER: Duration = Duration::from_secs(60);

#[tokio::test(start_paused = true)]
async fn typing_is_shown_at_once_and_every_four_seconds_until_the_turn_ends() {
    let comms = Comms::default();
    let context = context(Place::Private, "hi");
    let start = Instant::now();
    let turn = async {
        tokio::time::sleep(Duration::from_secs(9)).await;
        "ended"
    };
    assert_eq!(while_typing(&comms, &context, turn).await, "ended");
    assert_eq!((Instant::now() - start).as_secs(), 9);
    tokio::time::sleep(LONG_AFTER).await;
    assert_eq!(comms.typed_at(start), [0, 4, 8]);
}

#[tokio::test(start_paused = true)]
async fn a_failed_typing_call_ends_the_typing_and_not_the_turn() {
    for (fails_at, shown) in [(1, vec![0]), (2, vec![0, 4])] {
        let comms = Comms {
            typing_fails_at: Some(fails_at),
            ..Comms::default()
        };
        let context = context(Place::Private, "hi");
        let start = Instant::now();
        let turn = async {
            tokio::time::sleep(LONG_AFTER).await;
            "ended"
        };
        assert_eq!(while_typing(&comms, &context, turn).await, "ended");
        assert_eq!((Instant::now() - start), LONG_AFTER);
        assert_eq!(comms.typed_at(start), shown);
    }
}

/// `/stop`, a lost lease and the daemon's stop all drop the turn.
#[tokio::test(start_paused = true)]
async fn a_dropped_turn_shows_no_more_typing() {
    let comms = Comms::default();
    let context = context(Place::Private, "hi");
    let start = Instant::now();
    let turn = while_typing(&comms, &context, std::future::pending::<()>());
    let stopped = tokio::time::timeout(Duration::from_secs(5), turn).await;
    assert!(stopped.is_err(), "the turn was dropped");
    tokio::time::sleep(LONG_AFTER).await;
    assert_eq!(comms.typed_at(start), [0, 4]);
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_typing_call_does_not_hold_the_turn() {
    let comms = Comms {
        typing_hangs: true,
        ..Comms::default()
    };
    let context = context(Place::Private, "hi");
    let start = Instant::now();
    let turn = tokio::time::sleep(Duration::from_secs(1));
    while_typing(&comms, &context, turn).await;
    assert_eq!((Instant::now() - start).as_secs(), 1);
    assert_eq!(comms.typed_at(start), [0]);
}
