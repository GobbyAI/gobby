use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_chat::speech::ChatSpeech;
use gobby_chat::turn_output::TurnStreamError;
use gobby_chat::ws_config::{
    AttachedConfig, ChatMode, ConfigEffect, ConfigError, ConfigHost, ConfigWorktree, LiveConfig,
    PersonaDelivery, WorktreeSelector,
};
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_chat::ws_turn::{
    TurnChunk, TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnOutput, TurnRequest,
    TurnSession,
};
use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsDisconnectReason, WsFrame, WsLifecyclePort,
    WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::Notify;

const PROJECT: &str = "fixture-project";
const SESSION: &str = "22222222-0000-4000-8000-000000000001";
const MESSAGE_ID: &str = "fixture-message";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    Frame(Value),
    Set(WsConnectionId, String, bool),
    Reply(String, String, String),
    Stop(String),
}

#[derive(Default)]
struct Log(Mutex<Vec<Entry>>, Notify);

impl Log {
    fn push(&self, entry: Entry) {
        self.0.lock().expect("log").push(entry);
        self.1.notify_one();
    }

    fn entries(&self) -> Vec<Entry> {
        self.0.lock().expect("log").clone()
    }

    fn speech(&self) -> Vec<Entry> {
        self.entries()
            .into_iter()
            .filter(|entry| !matches!(entry, Entry::Frame(_)))
            .collect()
    }

    async fn wait_for(&self, terminal: impl Fn(&Value) -> bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if self
                    .entries()
                    .iter()
                    .any(|entry| matches!(entry, Entry::Frame(frame) if terminal(frame)))
                {
                    return;
                }
                self.1.notified().await;
            }
        })
        .await
        .expect("terminal frame");
    }

    async fn wait_for_done(&self, request: &str) {
        self.wait_for(|frame| frame["done"] == true && frame["request_id"] == request)
            .await;
    }
}

struct Output(Arc<Log>);

impl WsSender for Output {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async move {
            if let WsFrame::Text(text) = frame {
                self.0.push(Entry::Frame(
                    serde_json::from_str(&text).expect("JSON reply"),
                ));
            }
            Ok(())
        })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

struct FakeSpeech(Arc<Log>);

impl ChatSpeech for FakeSpeech {
    fn set_speech<'a>(
        &'a self,
        connection: WsConnectionId,
        session_id: &'a str,
        enabled: bool,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.0
                .push(Entry::Set(connection, session_id.to_owned(), enabled));
        })
    }

    fn final_reply<'a>(
        &'a self,
        session_id: &'a str,
        reply_id: &'a str,
        text: &'a str,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.0.push(Entry::Reply(
                session_id.to_owned(),
                reply_id.to_owned(),
                text.to_owned(),
            ));
        })
    }

    fn stop<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.0.push(Entry::Stop(session_id.to_owned())) })
    }
}

#[derive(Default)]
struct FakeHost {
    started: Notify,
}

impl TurnHost for FakeHost {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        _session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move {
            Ok(Some(TurnIdentity {
                conversation_id: conversation.into(),
                project_id: PROJECT.into(),
                session_id: SESSION.into(),
            }))
        })
    }

    fn prepare<'a>(&'a self, _request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            Ok(TurnSession {
                config: LiveConfig {
                    mode: ChatMode::Plan,
                    provider: Some("claude".into()),
                    ..LiveConfig::default()
                },
                message_id: MESSAGE_ID.into(),
                session_ref: "fixture-project#1".into(),
                current_branch: None,
                worktree_path: None,
                plan_auto_switch: false,
                available_commands: None,
            })
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            let chunks: &[&str] = match request.content.as_str() {
                "block" => {
                    output
                        .chunk(chunk("unfinished"))
                        .await
                        .map_err(|_| TurnStreamError::OutputClosed)?;
                    self.started.notify_one();
                    std::future::pending::<()>().await;
                    &[]
                }
                "fail" => {
                    output
                        .chunk(chunk("partial"))
                        .await
                        .map_err(|_| TurnStreamError::OutputClosed)?;
                    return Err(TurnStreamError::Internal);
                }
                "blank" => &["  ", "\n"],
                _ => &["hello ", "world"],
            };
            for text in chunks {
                output
                    .chunk(chunk(text))
                    .await
                    .map_err(|_| TurnStreamError::OutputClosed)?;
            }
            Ok(TurnCompletion {
                sdk_session_id: "fixture-sdk-session".into(),
                tool_calls_count: 0,
                usage: None,
                context_window: None,
                duration_ms: None,
            })
        })
    }

    fn end<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _reason: TurnEnd,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move { Ok(()) })
    }
}

impl ConfigHost for FakeHost {
    fn attached<'a>(
        &'a self,
        _: &'a Caller,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<AttachedConfig>, ConfigError>> {
        Box::pin(async { Ok(None) })
    }

    fn worktree<'a>(
        &'a self,
        _: &'a Caller,
        _: Option<&'a str>,
        _: WorktreeSelector<'a>,
    ) -> BoxFut<'a, Result<ConfigWorktree, ConfigError>> {
        panic!("unexpected worktree lookup")
    }

    fn validate_agent<'a>(
        &'a self,
        _: &'a Caller,
        _: Option<&'a str>,
        _: Option<&'a str>,
        _: &'a str,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        panic!("unexpected agent lookup")
    }

    fn apply<'a>(
        &'a self,
        _: &'a Caller,
        _: ConfigEffect<'a>,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async { Ok(()) })
    }

    fn dispatch_persona<'a>(
        &'a self,
        _: &'a Caller,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> BoxFut<'a, PersonaDelivery> {
        panic!("unexpected persona delivery")
    }
}

fn chunk(text: &str) -> TurnChunk {
    TurnChunk {
        content: text.to_owned(),
        content_blocks: Vec::new(),
    }
}

struct Fixture {
    runtime: ChatRuntime,
    host: Arc<FakeHost>,
    log: Arc<Log>,
}

fn fixture() -> Fixture {
    let host = Arc::new(FakeHost::default());
    let log = Arc::new(Log::default());
    let runtime = ChatRuntime::with_config_host(host.clone())
        .with_turn_host(host.clone())
        .with_speech(Arc::new(FakeSpeech(log.clone())));
    Fixture { runtime, host, log }
}

fn connection(log: &Arc<Log>, project: &str) -> WsConnection {
    WsConnection {
        id: WsConnectionId::new(1),
        caller: Caller::BrowserConfined(Confinement {
            user_id: "fixture-user".into(),
            project_id: project.into(),
            session_id: Some(SESSION.into()),
            run_id: None,
            expires_at: i64::MAX,
        }),
        sender: Arc::new(Output(log.clone())),
    }
}

async fn dispatch(runtime: &ChatRuntime, connection: &WsConnection, frame: Value) {
    let claim = runtime
        .claims()
        .iter()
        .find(|claim| frame["type"] == claim.message_type)
        .expect("chat claim");
    runtime
        .handle(connection, claim.message_type, frame)
        .await
        .expect("chat dispatch");
}

fn turn(request: &str, content: &str) -> Value {
    json!({"type":"chat_message", "conversation_id":"shared", "request_id":request, "content":content})
}

fn spoken(text: &str) -> Entry {
    Entry::Reply(SESSION.into(), MESSAGE_ID.into(), text.into())
}

fn stopped() -> Entry {
    Entry::Stop(SESSION.into())
}

async fn complete(fixture: &Fixture, connection: &WsConnection, request: &str) {
    dispatch(&fixture.runtime, connection, turn(request, "hello")).await;
    fixture.log.wait_for_done(request).await;
}

async fn start_blocked(fixture: &Fixture, connection: &WsConnection, request: &str) {
    dispatch(&fixture.runtime, connection, turn(request, "block")).await;
    tokio::time::timeout(Duration::from_secs(2), fixture.host.started.notified())
        .await
        .expect("blocked stream running");
}

#[tokio::test]
async fn boolean_tts_choice_reaches_speech_for_the_admitted_session() {
    let fixture = fixture();
    let owner = connection(&fixture.log, PROJECT);
    for (request, enabled) in [("on", true), ("off", false)] {
        let mut frame = turn(request, "hello");
        frame["tts_enabled"] = json!(enabled);
        dispatch(&fixture.runtime, &owner, frame).await;
        fixture.log.wait_for_done(request).await;
    }
    let choices: Vec<_> = fixture
        .log
        .speech()
        .into_iter()
        .filter(|entry| matches!(entry, Entry::Set(..)))
        .collect();
    assert_eq!(
        choices,
        [
            Entry::Set(owner.id, SESSION.into(), true),
            Entry::Set(owner.id, SESSION.into(), false),
        ]
    );
}

#[tokio::test]
async fn absent_non_boolean_or_refused_tts_choice_sets_nothing() {
    let fixture = fixture();
    let owner = connection(&fixture.log, PROJECT);
    complete(&fixture, &owner, "absent").await;
    let mut text_choice = turn("text", "hello");
    text_choice["tts_enabled"] = json!("true");
    dispatch(&fixture.runtime, &owner, text_choice).await;
    fixture.log.wait_for_done("text").await;

    let refused_log = Arc::new(Log::default());
    let refused = connection(&refused_log, "wrong-project");
    let mut refused_choice = turn("refused", "hello");
    refused_choice["tts_enabled"] = json!(true);
    dispatch(&fixture.runtime, &refused, refused_choice).await;
    refused_log.wait_for(|frame| frame["type"] == "error").await;
    assert_eq!(
        fixture.log.speech(),
        [
            stopped(),
            spoken("hello world"),
            stopped(),
            spoken("hello world"),
        ]
    );
}

#[tokio::test]
async fn completed_turn_hands_the_whole_reply_once_just_before_done() {
    let fixture = fixture();
    let owner = connection(&fixture.log, PROJECT);
    complete(&fixture, &owner, "spoken").await;
    assert_eq!(fixture.log.speech(), [stopped(), spoken("hello world")]);
    let entries = fixture.log.entries();
    let reply = entries
        .iter()
        .position(|entry| matches!(entry, Entry::Reply(..)))
        .expect("reply handed to speech");
    assert!(
        matches!(&entries[reply + 1], Entry::Frame(frame) if frame["done"] == true),
        "reply precedes the done frame directly"
    );
}

#[tokio::test]
async fn blank_failed_or_stopped_turn_speaks_nothing() {
    let fixture = fixture();
    let owner = connection(&fixture.log, PROJECT);
    dispatch(&fixture.runtime, &owner, turn("blank", "blank")).await;
    fixture.log.wait_for_done("blank").await;
    dispatch(&fixture.runtime, &owner, turn("fail", "fail")).await;
    fixture
        .log
        .wait_for(|frame| {
            matches!(frame["type"].as_str(), Some("error" | "chat_error"))
                && frame["request_id"] == "fail"
        })
        .await;
    start_blocked(&fixture, &owner, "stopped").await;
    dispatch(
        &fixture.runtime,
        &owner,
        json!({"type":"stop_chat", "conversation_id":"shared"}),
    )
    .await;
    assert!(
        !fixture
            .log
            .speech()
            .iter()
            .any(|entry| matches!(entry, Entry::Reply(..)))
    );
    assert!(fixture.log.entries().iter().any(|entry| {
        matches!(entry, Entry::Frame(frame) if frame["request_id"] == "fail"
            && frame["type"] == "chat_error"
            && frame["error"] == "An error occurred. Check daemon logs for details.")
    }));
}

#[tokio::test]
async fn explicit_stop_always_and_implicit_stop_on_a_running_turn_stop_speech() {
    let fixture = fixture();
    let owner = connection(&fixture.log, PROJECT);
    complete(&fixture, &owner, "first").await;
    let foreign_log = Arc::new(Log::default());
    let foreign = connection(&foreign_log, "wrong-project");
    dispatch(
        &fixture.runtime,
        &foreign,
        json!({"type":"stop_chat", "conversation_id":"shared"}),
    )
    .await;
    assert_eq!(fixture.log.speech(), [stopped(), spoken("hello world")]);

    dispatch(
        &fixture.runtime,
        &owner,
        json!({"type":"stop_chat", "conversation_id":"shared"}),
    )
    .await;
    complete(&fixture, &owner, "second").await;
    dispatch(&fixture.runtime, &owner, json!({"type":"stop_chat"})).await;
    start_blocked(&fixture, &owner, "running").await;
    dispatch(&fixture.runtime, &owner, json!({"type":"stop_chat"})).await;
    assert_eq!(
        fixture.log.speech(),
        [
            stopped(),
            spoken("hello world"),
            stopped(),
            stopped(),
            spoken("hello world"),
            stopped(),
            stopped(),
        ]
    );
}

#[tokio::test]
async fn superseding_clearing_deleting_and_reconfiguring_stop_speech() {
    let fixture = fixture();
    let owner = connection(&fixture.log, PROJECT);
    start_blocked(&fixture, &owner, "old").await;
    complete(&fixture, &owner, "successor").await;
    dispatch(
        &fixture.runtime,
        &owner,
        json!({"type":"clear_chat", "conversation_id":"shared"}),
    )
    .await;
    complete(&fixture, &owner, "after-clear").await;
    dispatch(
        &fixture.runtime,
        &owner,
        json!({"type":"set_provider", "conversation_id":"shared", "provider":"codex"}),
    )
    .await;
    complete(&fixture, &owner, "after-switch").await;
    dispatch(
        &fixture.runtime,
        &owner,
        json!({"type":"delete_chat", "conversation_id":"shared"}),
    )
    .await;
    assert_eq!(
        fixture.log.speech(),
        [
            stopped(),
            stopped(),
            spoken("hello world"),
            stopped(),
            stopped(),
            spoken("hello world"),
            stopped(),
            stopped(),
            spoken("hello world"),
            stopped(),
        ]
    );
}

#[tokio::test]
async fn refused_clear_delete_and_reconfigure_stop_nothing() {
    let fixture = fixture();
    let owner = connection(&fixture.log, PROJECT);
    complete(&fixture, &owner, "live").await;
    let foreign_log = Arc::new(Log::default());
    let foreign = connection(&foreign_log, "wrong-project");
    for frame in [
        json!({"type":"clear_chat", "conversation_id":"shared"}),
        json!({"type":"delete_chat", "conversation_id":"shared"}),
        json!({"type":"set_provider", "conversation_id":"shared", "provider":"codex"}),
    ] {
        dispatch(&fixture.runtime, &foreign, frame).await;
    }
    let refusals = foreign_log
        .entries()
        .iter()
        .filter(|entry| matches!(entry, Entry::Frame(frame) if frame["type"] == "error"))
        .count();
    assert_eq!(refusals, 3, "every foreign frame is refused");
    assert_eq!(fixture.log.speech(), [stopped(), spoken("hello world")]);
}

#[tokio::test]
async fn pending_project_mismatch_sets_and_stops_nothing() {
    let fixture = fixture();
    let operator_log = Arc::new(Log::default());
    let mut operator = connection(&operator_log, PROJECT);
    operator.caller = Caller::BreakGlass;
    dispatch(
        &fixture.runtime,
        &operator,
        json!({"type":"set_project", "conversation_id":"pending", "project_id":"successor-project"}),
    )
    .await;
    let owner = connection(&fixture.log, PROJECT);
    dispatch(
        &fixture.runtime,
        &owner,
        json!({"type":"chat_message", "conversation_id":"pending", "request_id":"mismatch",
               "content":"hello", "tts_enabled":true}),
    )
    .await;
    fixture
        .log
        .wait_for(|frame| frame["type"] == "error" && frame["request_id"] == "mismatch")
        .await;
    assert!(fixture.log.speech().is_empty());
}

#[tokio::test]
async fn disconnect_leaves_speech_running() {
    let fixture = fixture();
    let owner = connection(&fixture.log, PROJECT);
    start_blocked(&fixture, &owner, "running").await;
    fixture
        .runtime
        .disconnected(&owner, WsDisconnectReason::SocketClose)
        .await
        .expect("disconnect");
    assert_eq!(fixture.log.speech(), [stopped()]);
}
