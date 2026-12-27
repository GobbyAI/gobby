use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use gobby_chat::turn_output::TurnStreamError;
use gobby_chat::ws_config::{ChatMode, LiveConfig};
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_chat::ws_observe::{
    CliDelivery, CliMessage, CliReceipt, ContinueRequest, ContinuedSession, FallbackContext,
    ObservationBinding, ObserveError, ObserveHost, ObserveMetadata, ObservedSession,
    ObservedSessionType,
};
use gobby_chat::ws_turn::{
    TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnOutput, TurnRequest, TurnSession,
};
use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsDisconnectReason, WsFrame, WsLifecyclePort,
    WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

const OBSERVED_SESSION: &str = "11111111-0000-4000-8000-000000000001";
const SOURCE_SESSION: &str = "11111111-0000-4000-8000-000000000002";
const QUEUED_MESSAGE: &str = "11111111-0000-4000-8000-000000000003";

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!(
            "../../../tests/contracts/v3/chat_ws_",
            $name,
            ".json"
        ))
    };
}

#[derive(Default)]
struct Output(Mutex<Vec<Value>>);

impl WsSender for Output {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let WsFrame::Text(text) = frame else {
            panic!("observation claims send JSON text");
        };
        let value = serde_json::from_str(&text).expect("JSON WebSocket reply");
        self.0.lock().expect("reply log").push(value);
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        panic!("observation claims keep the connection open");
    }
}

fn decode_frame(encoded: &Value, replacements: &[(&str, &str)]) -> Value {
    let mut frame = encoded.as_str().expect("encoded fixture frame").to_owned();
    for (alias, id) in replacements {
        frame = frame.replace(alias, id);
    }
    serde_json::from_str(&frame).expect("recorded frame JSON")
}

struct Replay {
    replies: Vec<Value>,
    expected: Vec<Value>,
}

async fn dispatch(runtime: &ChatRuntime, connection: &WsConnection, frame: Value) {
    let claim = runtime
        .claims()
        .iter()
        .find(|claim| frame["type"] == claim.message_type)
        .expect("recorded observation message has an exact claim");
    runtime
        .handle(connection, claim.message_type, frame)
        .await
        .expect("observation dispatch completed");
}

async fn replay(recording: &str, reply_aliases: &[(&str, &str)]) -> Replay {
    let fixture: Value = serde_json::from_str(recording).expect("recorded fixture JSON");
    let runtime = ChatRuntime::default().with_observe_host(Arc::new(Host::captures()));
    let (connection, output) = connect(1, Caller::BreakGlass);

    for encoded in fixture["invocation"]["frames"]
        .as_array()
        .expect("request frames")
    {
        let frame = decode_frame(
            encoded,
            &[
                ("@session_id:observed@", OBSERVED_SESSION),
                ("@session_id:source@", SOURCE_SESSION),
            ],
        );
        dispatch(&runtime, &connection, frame).await;
    }
    let expected = fixture["response"]
        .as_array()
        .expect("recorded response frames")
        .iter()
        .skip(1) // The daemon sends connection_established.
        .map(|encoded| decode_frame(encoded, reply_aliases))
        .collect();
    let replies = replies(&output);
    Replay { replies, expected }
}

#[tokio::test]
async fn recorded_attach_to_session() {
    let result = replay(
        fixture!("attach_to_session"),
        &[("@uuid:2@", OBSERVED_SESSION)],
    )
    .await;
    assert_eq!(result.replies, result.expected, "recorded attach metadata");
}

#[tokio::test]
async fn recorded_detach_from_session() {
    let result = replay(fixture!("detach_from_session"), &[]).await;
    assert_eq!(result.replies, result.expected, "recorded detach reply");
}

#[tokio::test]
async fn recorded_continue_in_chat() {
    // Terminal continuation retains the durable source, destination and conversation ID.
    let result = replay(
        fixture!("continue_in_chat"),
        &[("@uuid:2@", SOURCE_SESSION)],
    )
    .await;
    assert_eq!(
        result.replies, result.expected,
        "recorded mode_changed before session_continued"
    );
}

#[tokio::test]
async fn recorded_send_to_cli_session() {
    let result = replay(
        fixture!("send_to_cli_session"),
        &[("@uuid:2@", QUEUED_MESSAGE), ("@uuid:3@", OBSERVED_SESSION)],
    )
    .await;
    assert_eq!(
        result.replies, result.expected,
        "recorded queued CLI message"
    );
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    Read(String),
    Bind {
        connection: u64,
        previous: Option<String>,
        next: Option<String>,
    },
    Unbind(u64),
    CheckResume(String),
    Release(String),
    Continue {
        source: String,
        conversation: String,
        project: String,
        provider: Option<String>,
        fallback_context: FallbackContext,
    },
    Prepare(String),
    Message {
        target: String,
        origin: Option<String>,
        content: String,
        client_id: Option<String>,
    },
}

struct Host {
    sessions: Mutex<HashMap<String, ObservedSession>>,
    subscriptions: Mutex<HashMap<WsConnectionId, String>>,
    events: Mutex<Vec<Event>>,
    delivery: Mutex<CliDelivery>,
    carry: Option<String>,
}

impl Host {
    fn captures() -> Self {
        let mut sessions = HashMap::new();
        sessions.insert(
            OBSERVED_SESSION.into(),
            ObservedSession {
                project_id: "fixture-project".into(),
                session_type: ObservedSessionType::Terminal,
                external_id: Some("chat_ws_attach_to_session/observed".into()),
                locally_owned: true,
                metadata: ObserveMetadata {
                    reference: "chat_ws_attach_to_session#1".into(),
                    status: "active".into(),
                    source: "claude".into(),
                    chat_mode: Some("plan".into()),
                    ..ObserveMetadata::default()
                },
            },
        );
        sessions.insert(
            SOURCE_SESSION.into(),
            ObservedSession {
                project_id: "fixture-project".into(),
                session_type: ObservedSessionType::Terminal,
                external_id: Some("fixture-source".into()),
                locally_owned: true,
                metadata: ObserveMetadata {
                    reference: "chat_ws_continue_in_chat#1".into(),
                    status: "active".into(),
                    source: "claude".into(),
                    chat_mode: Some("plan".into()),
                    ..ObserveMetadata::default()
                },
            },
        );
        Self {
            sessions: Mutex::new(sessions),
            subscriptions: Mutex::new(HashMap::new()),
            events: Mutex::new(Vec::new()),
            delivery: Mutex::new(CliDelivery::Queued),
            carry: None,
        }
    }

    fn record(&self, event: Event) {
        self.events.lock().expect("event log").push(event);
    }

    fn events(&self) -> Vec<Event> {
        std::mem::take(&mut *self.events.lock().expect("event log"))
    }
}

impl ObserveHost for Host {
    fn session<'a>(
        &'a self,
        _caller: &'a Caller,
        id: &'a str,
    ) -> BoxFut<'a, Result<Option<ObservedSession>, ObserveError>> {
        Box::pin(async move {
            self.record(Event::Read(id.into()));
            // Include foreign rows in this fake to exercise the runtime's second scope check.
            Ok(self.sessions.lock().expect("sessions").get(id).cloned())
        })
    }

    fn bind<'a>(
        &'a self,
        _caller: &'a Caller,
        connection: WsConnectionId,
        previous: Option<&'a ObservationBinding>,
        next: Option<&'a ObservationBinding>,
    ) -> BoxFut<'a, Result<(), ObserveError>> {
        Box::pin(async move {
            let mut subscriptions = self.subscriptions.lock().expect("subscriptions");
            if let Some(next) = next {
                subscriptions.insert(connection, next.session_id.clone());
            } else {
                subscriptions.remove(&connection);
            }
            self.record(Event::Bind {
                connection: connection.get(),
                previous: previous.map(|binding| binding.session_id.clone()),
                next: next.map(|binding| binding.session_id.clone()),
            });
            Ok(())
        })
    }

    fn unbind_connection(&self, connection: WsConnectionId) {
        if self
            .subscriptions
            .lock()
            .expect("subscriptions")
            .remove(&connection)
            .is_some()
        {
            self.record(Event::Unbind(connection.get()));
        }
    }

    fn resume_blocked<'a>(
        &'a self,
        _caller: &'a Caller,
        source_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, ObserveError>> {
        Box::pin(async move {
            self.record(Event::CheckResume(source_id.into()));
            Ok(None)
        })
    }

    fn release_source<'a>(
        &'a self,
        _caller: &'a Caller,
        source_id: &'a str,
    ) -> BoxFut<'a, Result<(), ObserveError>> {
        Box::pin(async move {
            self.record(Event::Release(source_id.into()));
            Ok(())
        })
    }

    fn continue_session<'a>(
        &'a self,
        _caller: &'a Caller,
        request: ContinueRequest<'a>,
    ) -> BoxFut<'a, Result<ContinuedSession, ObserveError>> {
        Box::pin(async move {
            tokio::task::yield_now().await;
            self.record(Event::Continue {
                source: request.source_session_id.into(),
                conversation: request.conversation_id.into(),
                project: request.project_id.into(),
                provider: request.provider.map(str::to_owned),
                fallback_context: request.fallback_context,
            });
            let sessions = self.sessions.lock().expect("sessions");
            let session = sessions
                .get(request.source_session_id)
                .expect("source fixture");
            Ok(ContinuedSession {
                session_id: request
                    .existing_session_id
                    .unwrap_or(request.conversation_id)
                    .into(),
                reference: session.metadata.reference.clone(),
                provider: request.provider.map(str::to_owned),
                model: request.model.map(str::to_owned),
                reasoning_effort: request.reasoning_effort.map(str::to_owned),
                mode: Some(ChatMode::Plan),
                resumed: self.carry.is_none(),
                resume_notice: None,
                injected_context: self.carry.clone(),
            })
        })
    }

    fn prepare_cli_attachments<'a>(
        &'a self,
        _caller: &'a Caller,
        session_id: &'a str,
        content: &'a str,
        attachments: &'a [Value],
    ) -> BoxFut<'a, Result<String, ObserveError>> {
        Box::pin(async move {
            self.record(Event::Prepare(session_id.into()));
            if attachments == [json!({"id": "fixture-attachment"})] {
                Ok(format!("{content} [prepared attachment]"))
            } else {
                Err(ObserveError {
                    code: "INVALID_ATTACHMENT",
                    message: "Attachment unavailable".into(),
                })
            }
        })
    }

    fn send_cli<'a>(
        &'a self,
        _caller: &'a Caller,
        message: CliMessage<'a>,
    ) -> BoxFut<'a, Result<CliReceipt, ObserveError>> {
        Box::pin(async move {
            self.record(Event::Message {
                target: message.session_id.into(),
                origin: message.attached_origin.map(str::to_owned),
                content: message.content.into(),
                client_id: message.client_message_id.map(str::to_owned),
            });
            Ok(CliReceipt {
                message_id: QUEUED_MESSAGE.into(),
                delivery: self
                    .delivery
                    .lock()
                    .expect("delivery configuration")
                    .clone(),
            })
        })
    }
}

#[derive(Default)]
struct CarryTurns(Mutex<Vec<Option<String>>>);

impl TurnHost for CarryTurns {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        _session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move {
            Ok(Some(TurnIdentity {
                conversation_id: conversation.into(),
                project_id: "fixture-project".into(),
                session_id: conversation.into(),
            }))
        })
    }

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            if request.request_id == "refused-start" {
                return Err("fixture provider start refused".into());
            }
            Ok(TurnSession {
                config: LiveConfig {
                    provider: Some("claude".into()),
                    ..LiveConfig::default()
                },
                message_id: request.request_id.clone(),
                session_ref: "fixture#1".into(),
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
        _output: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            self.0
                .lock()
                .expect("stream log")
                .push(request.injected_context.clone());
            Ok(TurnCompletion {
                sdk_session_id: "fixture-provider-id".into(),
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
        Box::pin(async { Ok(()) })
    }
}

async fn wait_for_frame(output: &Output, matches: impl Fn(&Value) -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if output.0.lock().expect("reply log").iter().any(&matches) {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("expected WebSocket reply");
}

#[tokio::test]
async fn continuation_context_survives_refused_start_and_is_consumed_once_by_its_destination() {
    let mut observation = Host::captures();
    observation
        .sessions
        .get_mut()
        .expect("sessions")
        .get_mut(SOURCE_SESSION)
        .expect("source session")
        .session_type = ObservedSessionType::WebChat;
    observation.carry = Some("private continuation carryover".into());
    let turns = Arc::new(CarryTurns::default());
    let runtime = ChatRuntime::default()
        .with_observe_host(Arc::new(observation))
        .with_turn_host(turns.clone());
    let (connection, output) = connect(17, Caller::BreakGlass);
    dispatch(
        &runtime,
        &connection,
        json!({
            "type":"continue_in_chat", "source_session_id":SOURCE_SESSION,
            "conversation_id":SOURCE_SESSION,
        }),
    )
    .await;
    let confirmation = replies(&output);
    assert!(
        confirmation
            .iter()
            .any(|frame| frame["type"] == "session_continued")
    );
    assert!(
        confirmation
            .iter()
            .all(|frame| !frame.to_string().contains("private continuation carryover"))
    );

    for (request, conversation, explicit_context) in [
        ("refused-start", SOURCE_SESSION, None),
        ("other-chat", OBSERVED_SESSION, None),
        ("successful-retry", SOURCE_SESSION, Some("explicit context")),
        ("next-turn", SOURCE_SESSION, None),
    ] {
        dispatch(
            &runtime,
            &connection,
            json!({
                "type":"chat_message", "request_id":request, "conversation_id":conversation,
                "content":"hello", "inject_context":explicit_context,
            }),
        )
        .await;
        wait_for_frame(&output, |frame| {
            frame["request_id"] == request
                && (frame["done"] == true
                    || matches!(frame["type"].as_str(), Some("error" | "chat_error")))
        })
        .await;
    }

    let streams = turns.0.lock().expect("stream log");
    assert_eq!(
        streams.len(),
        3,
        "refused start must not reach the provider stream"
    );
    assert!(
        streams[0].is_none(),
        "unrelated chat must not receive carryover"
    );
    let retry = streams[1].as_deref().expect("retry context");
    let carry = retry.find("private continuation carryover");
    let explicit = retry.find("explicit context");
    assert!(
        carry
            .zip(explicit)
            .is_some_and(|(carry, explicit)| carry < explicit),
        "private continuation context must precede the explicit frame context"
    );
    assert!(
        streams[2].is_none(),
        "carryover must be consumed after provider readiness"
    );
    assert!(
        replies(&output)
            .iter()
            .all(|frame| !frame.to_string().contains("private continuation carryover"))
    );
}

fn connect(id: u64, caller: Caller) -> (WsConnection, Arc<Output>) {
    let output = Arc::new(Output::default());
    let connection = WsConnection {
        id: WsConnectionId::new(id),
        caller,
        sender: output.clone(),
    };
    (connection, output)
}

fn confined(project: &str, session: Option<&str>) -> Caller {
    Caller::BrowserConfined(Confinement {
        user_id: "fixture-user".into(),
        project_id: project.into(),
        session_id: session.map(str::to_owned),
        run_id: None,
        expires_at: i64::MAX,
    })
}

fn replies(output: &Output) -> Vec<Value> {
    std::mem::take(&mut *output.0.lock().expect("reply log"))
}

#[tokio::test]
async fn recorded_attach_missing_id() {
    let result = replay(fixture!("attach_to_session_missing"), &[]).await;
    assert_eq!(
        result.replies, result.expected,
        "recorded missing attach ID"
    );
}

#[tokio::test]
async fn recorded_detach_missing_id() {
    let result = replay(fixture!("detach_from_session_missing"), &[]).await;
    assert_eq!(
        result.replies, result.expected,
        "recorded missing detach ID"
    );
}

#[tokio::test]
async fn recorded_continue_missing_source() {
    let result = replay(fixture!("continue_in_chat_missing_source"), &[]).await;
    assert_eq!(
        result.replies, result.expected,
        "recorded missing continuation source"
    );
}

#[tokio::test]
async fn recorded_send_without_content_or_attachments() {
    let result = replay(fixture!("send_to_cli_session_missing"), &[]).await;
    assert_eq!(
        result.replies, result.expected,
        "recorded missing CLI content"
    );
}

#[tokio::test]
async fn attach_detach_and_disconnect_isolate_each_connection_binding() {
    let host = Arc::new(Host::captures());
    let runtime = ChatRuntime::default().with_observe_host(host.clone());
    let (first, first_output) = connect(1, Caller::BreakGlass);
    let (second, second_output) = connect(2, Caller::BreakGlass);
    let attach = json!({"type":"attach_to_session","session_id":OBSERVED_SESSION});
    dispatch(&runtime, &first, attach.clone()).await;
    dispatch(&runtime, &second, attach).await;
    assert_eq!(
        replies(&first_output)[0]["type"],
        "attach_to_session_result"
    );
    assert_eq!(
        replies(&second_output)[0]["type"],
        "attach_to_session_result"
    );

    dispatch(
        &runtime,
        &first,
        json!({"type":"detach_from_session","session_id":SOURCE_SESSION}),
    )
    .await;
    let binding = runtime
        .observed_session(first.id)
        .expect("wrong detach leaves binding");
    assert_eq!(binding.session_id, OBSERVED_SESSION);
    for _ in 0..2 {
        runtime
            .disconnected(&second, WsDisconnectReason::SocketClose)
            .await
            .expect("disconnect cleans observation state");
    }
    assert_eq!(runtime.observed_session(second.id), None);
    assert_eq!(runtime.observed_session(first.id), Some(binding));
    assert_eq!(
        *host.subscriptions.lock().expect("subscriptions"),
        HashMap::from([(first.id, OBSERVED_SESSION.into())])
    );
    dispatch(
        &runtime,
        &first,
        json!({"type":"detach_from_session","session_id":OBSERVED_SESSION}),
    )
    .await;
    assert_eq!(runtime.observed_session(first.id), None);
    assert_eq!(
        replies(&first_output)[1],
        json!({
            "type":"detach_from_session_result","session_id":OBSERVED_SESSION,
        })
    );
    assert!(host.subscriptions.lock().expect("subscriptions").is_empty());

    assert_eq!(
        host.events(),
        [
            Event::Read(OBSERVED_SESSION.into()),
            Event::Bind {
                connection: 1,
                previous: None,
                next: Some(OBSERVED_SESSION.into())
            },
            Event::Read(OBSERVED_SESSION.into()),
            Event::Bind {
                connection: 2,
                previous: None,
                next: Some(OBSERVED_SESSION.into())
            },
            Event::Unbind(2),
            Event::Bind {
                connection: 1,
                previous: Some(OBSERVED_SESSION.into()),
                next: None
            },
        ]
    );
}

#[tokio::test]
async fn claim_known_refusals_do_not_read_and_foreign_rows_look_absent() {
    let host = Arc::new(Host::captures());
    let runtime = ChatRuntime::default().with_observe_host(host.clone());
    let (connection, output) = connect(1, confined("fixture-project", Some(OBSERVED_SESSION)));
    for frame in [
        json!({"type":"attach_to_session","session_id":SOURCE_SESSION}),
        json!({"type":"detach_from_session","session_id":SOURCE_SESSION}),
        json!({"type":"send_to_cli_session","session_id":SOURCE_SESSION,"content":"fixture"}),
        json!({"type":"continue_in_chat","source_session_id":OBSERVED_SESSION,"project_id":"foreign"}),
    ] {
        dispatch(&runtime, &connection, frame).await;
    }
    let frames = replies(&output);
    assert_eq!(frames.len(), 4);
    assert!(frames.iter().all(|frame| frame["code"] == "FORBIDDEN"));
    let (internal, internal_output) = connect(
        2,
        Caller::Internal {
            family: "fixture",
            on_behalf: None,
        },
    );
    let attach = json!({"type":"attach_to_session","session_id":OBSERVED_SESSION});
    dispatch(&runtime, &internal, attach.clone()).await;
    assert_eq!(replies(&internal_output)[0]["code"], "FORBIDDEN");
    assert!(
        host.events().is_empty(),
        "denied claims reach no read or effect"
    );

    let (foreign, foreign_output) = connect(3, confined("foreign", None));
    dispatch(&runtime, &foreign, attach.clone()).await;
    let denied = replies(&foreign_output);
    host.sessions
        .lock()
        .expect("sessions")
        .remove(OBSERVED_SESSION);
    dispatch(&runtime, &foreign, attach).await;
    assert_eq!(
        denied,
        [json!({
            "type":"error","code":"NOT_FOUND","message":format!("Session not found: {OBSERVED_SESSION}"),
        })]
    );
    assert_eq!(
        replies(&foreign_output),
        denied,
        "foreign and missing frames match"
    );
    assert_eq!(runtime.observed_session(foreign.id), None);
    assert_eq!(
        host.events(),
        [
            Event::Read(OBSERVED_SESSION.into()),
            Event::Read(OBSERVED_SESSION.into())
        ]
    );
}

#[tokio::test]
async fn continuation_checks_machine_ownership_then_releases_before_resuming() {
    let host = Arc::new(Host::captures());
    host.sessions
        .lock()
        .expect("sessions")
        .get_mut(SOURCE_SESSION)
        .expect("source fixture")
        .locally_owned = false;
    let runtime = ChatRuntime::default().with_observe_host(host.clone());
    let (connection, output) = connect(1, confined("fixture-project", Some(SOURCE_SESSION)));
    let request = json!({
        "type":"continue_in_chat","source_session_id":SOURCE_SESSION,
        "conversation_id":"new-conversation","provider":"codex","fallbackContext":"summary",
    });
    dispatch(&runtime, &connection, request.clone()).await;
    assert_eq!(
        replies(&output),
        [json!({
            "type":"error","code":"ERROR",
            "message":"Failed to release source session: source session is not owned by this machine",
        })]
    );
    assert_eq!(runtime.conversation(SOURCE_SESSION), None);
    assert_eq!(host.events(), [Event::Read(SOURCE_SESSION.into())]);

    host.sessions
        .lock()
        .expect("sessions")
        .get_mut(SOURCE_SESSION)
        .expect("source fixture")
        .locally_owned = true;
    dispatch(&runtime, &connection, request).await;
    assert_eq!(
        host.events(),
        [
            Event::Read(SOURCE_SESSION.into()),
            Event::CheckResume(SOURCE_SESSION.into()),
            Event::Release(SOURCE_SESSION.into()),
            Event::Continue {
                source: SOURCE_SESSION.into(),
                conversation: SOURCE_SESSION.into(),
                project: "fixture-project".into(),
                provider: Some("codex".into()),
                fallback_context: FallbackContext::Summary,
            },
        ]
    );
    let frames = replies(&output);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["type"], "mode_changed");
    assert_eq!(frames[1]["type"], "session_continued");
    assert_eq!(frames[1]["db_session_id"], SOURCE_SESSION);
    let live = runtime
        .conversation(SOURCE_SESSION)
        .expect("registered continuation");
    assert_eq!(live.session_id, SOURCE_SESSION);
    assert_eq!(live.project_id, "fixture-project");
    assert_eq!(runtime.conversation("new-conversation"), None);
}

#[tokio::test]
async fn continuation_reserves_one_destination_for_its_source() {
    let host = Arc::new(Host::captures());
    for session in host.sessions.lock().expect("sessions").values_mut() {
        session.session_type = ObservedSessionType::WebChat;
    }
    let runtime = ChatRuntime::default().with_observe_host(host.clone());
    let (first, first_output) = connect(1, confined("fixture-project", None));
    let (second, second_output) = connect(2, confined("fixture-project", None));
    let first_request = json!({
        "type":"continue_in_chat","source_session_id":SOURCE_SESSION,
        "conversation_id":"shared-destination",
    });
    let second_request = json!({
        "type":"continue_in_chat","source_session_id":OBSERVED_SESSION,
        "conversation_id":"shared-destination",
    });
    tokio::join!(
        biased;
        dispatch(&runtime, &first, first_request),
        dispatch(&runtime, &second, second_request),
    );

    let frames = replies(&first_output);
    assert_eq!(frames[1]["type"], "session_continued");
    assert_eq!(frames[1]["source_session_id"], SOURCE_SESSION);
    let frames = replies(&second_output);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["type"], "error");
    let sources: Vec<_> = host
        .events()
        .into_iter()
        .filter_map(|event| match event {
            Event::Continue { source, .. } => Some(source),
            _ => None,
        })
        .collect();
    assert_eq!(sources, [SOURCE_SESSION]);
    assert_eq!(
        runtime
            .conversation("shared-destination")
            .expect("registered destination")
            .session_id,
        "shared-destination"
    );
}

#[tokio::test]
async fn continuation_reconciles_the_mode_and_provider_of_a_reused_session() {
    let runtime = ChatRuntime::default().with_observe_host(Arc::new(Host::captures()));
    let original = LiveConfig {
        provider: Some("claude".into()),
        workspace_generation: 3,
        ..LiveConfig::default()
    };
    runtime.register_configured_conversation(
        SOURCE_SESSION.into(),
        LiveConversation {
            session_id: SOURCE_SESSION.into(),
            project_id: "fixture-project".into(),
            last_activity: Utc::now(),
        },
        original.clone(),
    );
    let (connection, output) = connect(1, confined("fixture-project", Some(SOURCE_SESSION)));
    dispatch(
        &runtime,
        &connection,
        json!({
            "type":"continue_in_chat","source_session_id":SOURCE_SESSION,"provider":"codex",
        }),
    )
    .await;

    let frames = replies(&output);
    assert_eq!(frames[0]["mode"], "plan");
    assert_eq!(frames[1]["db_session_id"], SOURCE_SESSION);
    assert_eq!(frames[1]["source"], "codex");
    assert_eq!(
        runtime.live_configuration(SOURCE_SESSION),
        Some(LiveConfig {
            mode: ChatMode::Plan,
            provider: Some("codex".into()),
            ..original
        })
    );
}

#[tokio::test]
async fn cli_message_requires_admitted_attachments_and_reports_the_delivery_outcome() {
    let host = Arc::new(Host::captures());
    let runtime = ChatRuntime::default().with_observe_host(host.clone());
    let (connection, output) = connect(1, confined("fixture-project", Some(OBSERVED_SESSION)));
    dispatch(
        &runtime,
        &connection,
        json!({"type":"attach_to_session","session_id":OBSERVED_SESSION}),
    )
    .await;
    assert_eq!(replies(&output)[0]["type"], "attach_to_session_result");
    host.events();

    dispatch(&runtime, &connection, json!({
        "type":"send_to_cli_session","session_id":OBSERVED_SESSION,"attachments":[{"id":"foreign"}],
    })).await;
    assert_eq!(replies(&output)[0]["code"], "INVALID_ATTACHMENT");
    assert_eq!(
        host.events(),
        [
            Event::Read(OBSERVED_SESSION.into()),
            Event::Prepare(OBSERVED_SESSION.into())
        ]
    );

    let request = json!({
        "type":"send_to_cli_session","session_id":OBSERVED_SESSION,
        "content":"  fixture  ","client_message_id":"client-id",
        "attachments":[{"id":"fixture-attachment"}],"origin_session_id":"forged",
    });
    dispatch(&runtime, &connection, request.clone()).await;
    let queued = replies(&output);
    assert_eq!(
        queued,
        [json!({
            "type":"send_to_cli_session_result","session_id":OBSERVED_SESSION,
            "message_id":QUEUED_MESSAGE,"client_message_id":"client-id",
            "status":"queued","delivered":false,"delivery_method":"hook_piggyback",
        })]
    );
    let expected = [
        Event::Read(OBSERVED_SESSION.into()),
        Event::Prepare(OBSERVED_SESSION.into()),
        Event::Message {
            target: OBSERVED_SESSION.into(),
            origin: Some(OBSERVED_SESSION.into()),
            content: "fixture [prepared attachment]".into(),
            client_id: Some("client-id".into()),
        },
    ];
    assert_eq!(host.events(), expected);

    *host.delivery.lock().expect("delivery configuration") = CliDelivery::Delivered {
        method: "native".into(),
    };
    dispatch(&runtime, &connection, request).await;
    assert_eq!(host.events(), expected);
    assert_eq!(
        replies(&output),
        [json!({
            "type":"send_to_cli_session_result","session_id":OBSERVED_SESSION,
            "message_id":QUEUED_MESSAGE,"client_message_id":"client-id",
            "status":"delivered","delivered":true,"delivery_method":"native",
        })]
    );
}
