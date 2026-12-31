use std::sync::{Arc, Mutex};

use gobby_chat::turn_output::TurnStreamError;
use gobby_chat::ws_config::{
    AttachedConfig, ChatMode, ConfigEffect, ConfigError, ConfigHost, ConfigWorktree, LiveConfig,
    PersonaDelivery, WorktreeSelector,
};
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_chat::ws_turn::{
    TurnChunk, TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnOutput, TurnRequest,
    TurnSession, TurnUsage,
};
use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::Notify;

const SESSION: &str = "22222222-0000-4000-8000-000000000001";
const DELETED_SESSION: &str = "22222222-0000-4000-8000-000000000002";
const SESSION_REF: &str = "fixture-project#1";
const MESSAGE_ID: &str = "fixture-message";

#[path = "ws_turn/output_events.rs"]
mod output_events;
#[path = "ws_turn/recipients.rs"]
mod recipients;
#[path = "ws_turn/terminal_events.rs"]
mod terminal_events;

#[derive(Default)]
struct Output(Mutex<Vec<Value>>, Notify);

impl WsSender for Output {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        if let WsFrame::Text(text) = frame {
            self.0
                .lock()
                .expect("replies")
                .push(serde_json::from_str(&text).expect("JSON reply"));
            self.1.notify_one();
        }
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!(
            "../../../tests/contracts/v3/chat_ws_",
            $name,
            ".json"
        ))
    };
}

fn decode(frame: &Value) -> Value {
    let bytes = frame
        .as_str()
        .expect("recorded frame")
        .replace("@session_id:deleted@", DELETED_SESSION)
        .replace("@uuid:2@", SESSION)
        .replace("@alias:1@", SESSION_REF)
        .replace("@alias:2@", MESSAGE_ID);
    serde_json::from_str(&bytes).expect("recorded JSON")
}

async fn dispatch(runtime: &ChatRuntime, connection: &WsConnection, frame: Value) {
    let claim = runtime
        .claims()
        .iter()
        .find(|claim| frame["type"] == claim.message_type)
        .expect("turn claim");
    runtime
        .handle(connection, claim.message_type, frame)
        .await
        .expect("turn dispatch");
}

async fn replay(recording: &str) -> (Vec<Value>, Vec<Value>) {
    let recording: Value = serde_json::from_str(recording).expect("recording JSON");
    let runtime = ChatRuntime::default().with_turn_host(Arc::new(FakeHost::default()));
    let output = Arc::new(Output::default());
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller: Caller::BreakGlass,
        sender: output.clone(),
    };
    for frame in recording["invocation"]["frames"]
        .as_array()
        .expect("recorded requests")
    {
        dispatch(&runtime, &connection, decode(frame)).await;
    }
    let expected: Vec<Value> = recording["response"]
        .as_array()
        .expect("recorded responses")
        .iter()
        .skip(1)
        .map(decode)
        .collect();
    if expected.iter().any(|frame| frame["done"] == true) {
        output.wait_for_done().await;
    }
    let actual = std::mem::take(&mut *output.0.lock().expect("replies"));
    (actual, expected)
}

#[tokio::test]
async fn recorded_claude_turn() {
    let (actual, expected) = replay(fixture!("chat_message_claude")).await;
    assert_eq!(actual, expected, "recorded Claude turn");
}

#[tokio::test]
async fn recorded_codex_turn() {
    let (actual, expected) = replay(fixture!("chat_message_codex")).await;
    assert_eq!(actual, expected, "recorded Codex turn");
}

#[tokio::test]
async fn recorded_grok_turn() {
    let (actual, expected) = replay(fixture!("chat_message_grok")).await;
    assert_eq!(actual, expected, "recorded Grok turn");
}

#[tokio::test]
async fn recorded_invalid_provider_refusal() {
    let (actual, expected) = replay(fixture!("chat_message_invalid_provider")).await;
    assert_eq!(actual, expected, "recorded invalid provider refusal");
}

#[tokio::test]
async fn recorded_idle_stop_is_quiet() {
    let (actual, expected) = replay(fixture!("stop_chat")).await;
    assert_eq!(actual, expected, "recorded idle stop");
}

#[tokio::test]
async fn recorded_idle_clear() {
    let (actual, expected) = replay(fixture!("clear_chat")).await;
    assert_eq!(actual, expected, "recorded idle clear");
}

#[tokio::test]
async fn recorded_delete_by_conversation() {
    let (actual, expected) = replay(fixture!("delete_chat")).await;
    assert_eq!(actual, expected, "recorded delete by conversation");
}

#[tokio::test]
async fn recorded_delete_with_durable_session() {
    let (actual, expected) = replay(fixture!("delete_chat_session")).await;
    assert_eq!(actual, expected, "recorded delete with durable session");
}

const PROJECT: &str = "fixture-project";

impl Output {
    async fn wait_for_done(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if self
                    .0
                    .lock()
                    .expect("replies")
                    .iter()
                    .any(|frame| frame["done"] == true)
                {
                    return;
                }
                self.1.notified().await;
            }
        })
        .await
        .expect("terminal frame");
    }

    fn take(&self) -> Vec<Value> {
        std::mem::take(&mut *self.0.lock().expect("replies"))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Prepared(String),
    WakePrepared,
    WakeStream,
    Dropped(String),
    Ended(TurnIdentity, TurnEnd),
    ConfigurationStored,
}

#[derive(Default)]
struct FakeHost {
    events: Mutex<Vec<Event>>,
    started: Notify,
    pause_wake_preparation: bool,
    resume_configuration: Notify,
    resume_recipients: Notify,
}

struct BlockedStream<'a>(&'a FakeHost, &'a str);

impl Drop for BlockedStream<'_> {
    fn drop(&mut self) {
        self.0
            .events
            .lock()
            .expect("events")
            .push(Event::Dropped(self.1.to_owned()));
    }
}

fn fixture_provider(request: &TurnRequest) -> &str {
    request
        .provider
        .as_deref()
        .or_else(|| request.pending.as_ref()?.provider.as_deref())
        .or_else(|| request.live_config.as_ref()?.provider.as_deref())
        .unwrap_or("claude")
}

impl TurnHost for FakeHost {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move {
            let session_id = match conversation {
                "chat-ws-idle" => return Ok(None),
                "chat-ws-deleted" if session_hint == Some(DELETED_SESSION) => DELETED_SESSION,
                "chat-ws-deleted" => return Ok(None),
                _ => SESSION,
            };
            Ok(Some(TurnIdentity {
                conversation_id: conversation.into(),
                project_id: PROJECT.into(),
                session_id: session_id.into(),
            }))
        })
    }

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            let event = if request.content == recipients::WAKE_PROMPT {
                Event::WakePrepared
            } else {
                Event::Prepared(request.request_id.clone())
            };
            self.events.lock().expect("events").push(event);
            if self.pause_wake_preparation && request.content == recipients::WAKE_PROMPT {
                self.started.notify_one();
                self.resume_recipients.notified().await;
            }
            if request.content == "startup failure" {
                return Err("private fixture startup detail".into());
            }
            let provider = fixture_provider(request);
            Ok(TurnSession {
                config: LiveConfig {
                    mode: ChatMode::Plan,
                    provider: Some(provider.into()),
                    agent_name: Some("default".into()),
                    ..LiveConfig::default()
                },
                message_id: request
                    .message_id
                    .clone()
                    .unwrap_or_else(|| MESSAGE_ID.into()),
                session_ref: SESSION_REF.into(),
                current_branch: Some("main".into()),
                worktree_path: Some(".".into()),
                plan_auto_switch: provider == "claude",
                available_commands: (provider == "grok").then(Vec::new),
            })
        })
    }

    fn prepare_with_host_status<'a>(
        &'a self,
        request: &'a TurnRequest,
    ) -> BoxFut<'a, Result<(TurnSession, bool), String>> {
        Box::pin(async move {
            let session = self.prepare(request).await?;
            let started = self.pause_wake_preparation && request.content == recipients::WAKE_PROMPT;
            Ok((session, started))
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            if request.content == recipients::STAGED_STREAM {
                return recipients::staged_stream(self, output).await;
            }
            if request.content == "block" {
                let _stream = BlockedStream(self, &request.request_id);
                self.started.notify_one();
                std::future::pending::<()>().await;
            }
            let provider = fixture_provider(request);
            for event in output_events::script(&request.content, provider) {
                output
                    .event(event)
                    .await
                    .map_err(|_| TurnStreamError::OutputClosed)?;
            }
            output
                .chunk(TurnChunk {
                    content: format!("hello from the fake {provider} agent"),
                    content_blocks: Vec::new(),
                })
                .await
                .map_err(|_| TurnStreamError::OutputClosed)?;
            if request.content == recipients::WAKE_PROMPT {
                self.events.lock().expect("events").push(Event::WakeStream);
                self.started.notify_one();
            }
            if let Some(error) = terminal_events::stream_failure(&request.content) {
                return Err(error);
            }
            if let Some(completion) = output_events::completion(&request.content, provider) {
                return Ok(completion);
            }
            let sdk_session_id = match (request.content.as_str(), provider) {
                ("no sdk session", _) => "",
                (_, "codex") => "thread-1",
                (_, "grok") => "session-1",
                _ => "chat-ws-claude-session",
            };
            Ok(TurnCompletion {
                sdk_session_id: sdk_session_id.into(),
                tool_calls_count: 0,
                usage: (provider == "claude" && !sdk_session_id.is_empty()).then_some(TurnUsage {
                    cache_creation_input_tokens: Some(0),
                    cache_read_input_tokens: Some(0),
                    input_tokens: Some(0),
                    output_tokens: Some(0),
                    total_input_tokens: Some(0),
                }),
                context_window: None,
                duration_ms: None,
            })
        })
    }

    fn end<'a>(
        &'a self,
        target: &'a TurnIdentity,
        reason: TurnEnd,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.events
                .lock()
                .expect("events")
                .push(Event::Ended(target.clone(), reason));
            if self.pause_wake_preparation {
                self.started.notify_one();
            }
            Ok(())
        })
    }
}

fn scoped_connection(project: &str, session: Option<&str>) -> (WsConnection, Arc<Output>) {
    let output = Arc::new(Output::default());
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller: Caller::BrowserConfined(Confinement {
            user_id: "fixture-user".into(),
            project_id: project.into(),
            session_id: session.map(str::to_owned),
            run_id: None,
            expires_at: i64::MAX,
        }),
        sender: output.clone(),
    };
    (connection, output)
}

fn turn(request: &str, content: &str) -> Value {
    json!({"type":"chat_message", "conversation_id":"shared", "request_id":request, "content":content})
}

#[tokio::test]
async fn turn_completion_omits_unknown_sdk_session_and_usage() {
    let runtime = ChatRuntime::default().with_turn_host(Arc::new(FakeHost::default()));
    let (connection, output) = scoped_connection(PROJECT, Some(SESSION));
    dispatch(&runtime, &connection, turn("unknown-sdk", "no sdk session")).await;
    output.wait_for_done().await;

    let frames = output.take();
    let completions: Vec<_> = frames
        .iter()
        .filter(|frame| frame["done"] == true)
        .collect();
    assert_eq!(completions.len(), 1);
    let done = completions[0];
    assert_eq!(done["request_id"], "unknown-sdk");
    assert_eq!(done["tool_calls_count"], 0);
    assert!(done.get("usage").is_none());
    assert!(done.get("sdk_session_id").is_none(), "{done}");
}

fn target(conversation: &str, session: &str) -> TurnIdentity {
    TurnIdentity {
        conversation_id: conversation.into(),
        project_id: PROJECT.into(),
        session_id: session.into(),
    }
}

#[tokio::test]
async fn turn_uses_resolved_scope_and_updates_binding() {
    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::default().with_turn_host(host.clone());
    let (wrong, denied) = scoped_connection("wrong-project", Some(SESSION));
    let mut spoofed = turn("denied", "hello");
    spoofed["project_id"] = json!("wrong-project");
    dispatch(&runtime, &wrong, spoofed).await;
    assert_eq!(denied.take()[0]["type"], "error");
    assert!(runtime.conversation("shared").is_none());
    assert!(host.events.lock().expect("events").is_empty());

    let (owner, output) = scoped_connection(PROJECT, Some(SESSION));
    dispatch(&runtime, &owner, turn("allowed", "hello")).await;
    output.wait_for_done().await;
    assert_eq!(
        runtime.connection_conversation(owner.id),
        Some(("shared".into(), PROJECT.into()))
    );
    assert_eq!(
        runtime
            .conversation("shared")
            .expect("conversation")
            .session_id,
        SESSION
    );
    assert_eq!(
        *host.events.lock().expect("events"),
        [Event::Prepared("allowed".into())]
    );
}

#[tokio::test]
async fn stop_drops_the_active_stream_and_sends_one_interrupted_done() {
    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::default().with_turn_host(host.clone());
    let (connection, output) = scoped_connection(PROJECT, Some(SESSION));
    dispatch(&runtime, &connection, turn("old", "block")).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), host.started.notified())
        .await
        .expect("old stream running");
    let preceding = output.take();
    assert_eq!(
        preceding.last().expect("session frame")["type"],
        "session_info"
    );
    dispatch(
        &runtime,
        &connection,
        json!({"type":"stop_chat", "conversation_id":"shared"}),
    )
    .await;
    assert_eq!(
        output.take(),
        [json!({
            "type": "chat_stream", "request_id": "old", "conversation_id": "shared",
            "message_id": MESSAGE_ID, "content": "", "done": true, "interrupted": true,
        })]
    );
    dispatch(
        &runtime,
        &connection,
        json!({"type":"stop_chat", "conversation_id":"shared"}),
    )
    .await;
    assert!(output.take().is_empty());
    assert_eq!(
        *host.events.lock().expect("events"),
        [
            Event::Prepared("old".into()),
            Event::Dropped("old".into()),
            Event::Ended(target("shared", SESSION), TurnEnd::Stop),
        ]
    );
    queued_implicit_stop_leaves_successor_on_another_socket().await;
}

#[tokio::test]
async fn successor_starts_after_the_previous_stream_and_lifecycle_end() {
    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::default().with_turn_host(host.clone());
    let (connection, output) = scoped_connection(PROJECT, Some(SESSION));
    dispatch(&runtime, &connection, turn("old", "block")).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), host.started.notified())
        .await
        .expect("old stream running");
    output.take();
    dispatch(&runtime, &connection, turn("new", "hello")).await;
    output.wait_for_done().await;
    let frames = output.take();
    assert_eq!(frames.last().expect("terminal frame")["request_id"], "new");
    assert!(frames.iter().all(|frame| frame["request_id"] != "old"));
    assert_eq!(
        *host.events.lock().expect("events"),
        [
            Event::Prepared("old".into()),
            Event::Dropped("old".into()),
            Event::Ended(target("shared", SESSION), TurnEnd::Superseded),
            Event::Prepared("new".into()),
        ]
    );
}

#[tokio::test]
async fn cleanup_checks_live_and_historical_identity_before_recording_intent() {
    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::with_config_host(host.clone()).with_turn_host(host.clone());
    let (owner, output) = scoped_connection(PROJECT, Some(SESSION));
    dispatch(&runtime, &owner, turn("old", "block")).await;
    tokio::time::timeout(std::time::Duration::from_secs(2), host.started.notified())
        .await
        .expect("old stream running");
    output.take();
    let (foreign, denied) = scoped_connection(PROJECT, Some(DELETED_SESSION));
    dispatch(
        &runtime,
        &foreign,
        json!({"type":"delete_chat", "conversation_id":"shared", "session_id":DELETED_SESSION}),
    )
    .await;
    assert_eq!(denied.take()[0]["type"], "error");
    assert!(runtime.conversation("shared").is_some());
    assert_eq!(
        *host.events.lock().expect("events"),
        [Event::Prepared("old".into())]
    );

    dispatch(
        &runtime,
        &owner,
        json!({"type":"clear_chat", "conversation_id":"shared"}),
    )
    .await;
    assert_eq!(
        output.take(),
        [json!({"type":"chat_cleared", "conversation_id":"shared"})]
    );
    assert!(runtime.conversation("shared").is_none());
    assert!(runtime.connection_conversation(owner.id).is_none());

    dispatch(&runtime, &owner, json!({"type":"delete_chat", "conversation_id":"chat-ws-deleted", "session_id":DELETED_SESSION})).await;
    assert_eq!(output.take()[0]["type"], "error");
    dispatch(&runtime, &foreign, json!({"type":"delete_chat", "conversation_id":"chat-ws-deleted", "session_id":DELETED_SESSION})).await;
    assert_eq!(
        denied.take(),
        [json!({"type":"chat_deleted", "conversation_id":"chat-ws-deleted"})]
    );
    let (mut operator, operator_output) = scoped_connection(PROJECT, None);
    operator.id = WsConnectionId::new(3);
    operator.caller = Caller::BreakGlass;
    dispatch(&runtime, &operator, json!({"type":"set_project", "conversation_id":"chat-ws-deleted", "project_id":"successor-project"})).await;
    assert_eq!(operator_output.take()[0]["type"], "project_switched");
    dispatch(&runtime, &foreign, json!({"type":"delete_chat", "conversation_id":"chat-ws-deleted", "session_id":DELETED_SESSION})).await;
    assert_eq!(denied.take()[0]["type"], "error");
    assert_eq!(
        runtime
            .pending_configuration("chat-ws-deleted")
            .expect("successor config")
            .project_id
            .as_deref(),
        Some("successor-project")
    );
    assert_eq!(
        *host.events.lock().expect("events"),
        [
            Event::Prepared("old".into()),
            Event::Dropped("old".into()),
            Event::Ended(target("shared", SESSION), TurnEnd::Clear),
            Event::Ended(target("chat-ws-deleted", DELETED_SESSION), TurnEnd::Delete),
        ]
    );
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
        effect: ConfigEffect<'a>,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async move {
            match effect {
                ConfigEffect::CancelTurn { .. } => {
                    self.resume_configuration.notified().await;
                }
                ConfigEffect::PersistIdle { .. } => {
                    self.events
                        .lock()
                        .expect("events")
                        .push(Event::ConfigurationStored);
                }
                ConfigEffect::StopConversation { .. } => {}
                other => panic!("unexpected configuration effect {other:?}"),
            }
            Ok(())
        })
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

async fn queued_implicit_stop_leaves_successor_on_another_socket() {
    use std::future::{Future, poll_fn};
    use std::pin::pin;
    use std::task::Poll;
    use std::time::Duration;

    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::with_config_host(host.clone()).with_turn_host(host.clone());
    let (first, _) = scoped_connection(PROJECT, Some(SESSION));
    let (mut second, output) = scoped_connection(PROJECT, Some(SESSION));
    second.id = WsConnectionId::new(2);
    dispatch(&runtime, &first, turn("before-switch", "block")).await;
    tokio::time::timeout(Duration::from_secs(2), host.started.notified())
        .await
        .expect("old stream running");

    let mut switch = pin!(dispatch(
        &runtime,
        &first,
        json!({"type":"set_provider", "conversation_id":"shared", "provider":"codex"})
    ));
    let mut successor = pin!(dispatch(&runtime, &second, turn("after-switch", "block")));
    let mut implicit_stop = pin!(dispatch(&runtime, &first, json!({"type":"stop_chat"})));
    poll_fn(|cx| {
        assert!(
            switch.as_mut().poll(cx).is_pending(),
            "switch holds the lock at cancellation"
        );
        assert!(
            successor.as_mut().poll(cx).is_pending(),
            "successor queues first"
        );
        assert!(
            implicit_stop.as_mut().poll(cx).is_pending(),
            "implicit stop queues behind successor"
        );
        Poll::Ready(())
    })
    .await;
    host.resume_configuration.notify_one();
    switch.await;
    successor.await;
    implicit_stop.await;
    tokio::time::timeout(Duration::from_secs(2), host.started.notified())
        .await
        .expect("successor stream running");
    assert_eq!(
        runtime
            .live_configuration("shared")
            .expect("successor config")
            .provider
            .as_deref(),
        Some("codex")
    );
    assert_eq!(
        output.take().last().expect("session frame")["request_id"],
        "after-switch"
    );
    assert_eq!(
        *host.events.lock().expect("events"),
        [
            Event::Prepared("before-switch".into()),
            Event::Dropped("before-switch".into()),
            Event::ConfigurationStored,
            Event::Prepared("after-switch".into()),
        ]
    );
    dispatch(&runtime, &second, json!({"type":"stop_chat"})).await;
    assert_eq!(
        output.take(),
        [json!({
            "type": "chat_stream", "request_id": "after-switch", "conversation_id": "shared",
            "message_id": MESSAGE_ID, "content": "", "done": true, "interrupted": true,
        })]
    );
    assert!(host.events.lock().expect("events").ends_with(&[
        Event::Dropped("after-switch".into()),
        Event::Ended(target("shared", SESSION), TurnEnd::Stop),
    ]));
}
