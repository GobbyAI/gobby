use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_chat::caller_turn::{CallerTurn, CallerTurnEnd};
use gobby_chat::speech::ChatSpeech;
use gobby_chat::turn_output::TurnStreamError;
use gobby_chat::ws_config::{ChatMode, LiveConfig};
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_chat::ws_turn::{
    TurnChunk, TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnOutput, TurnRequest,
    TurnSession,
};
use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsLifecyclePort, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::Notify;

const PROJECT: &str = "fixture-project";
const SESSION: &str = "22222222-0000-4000-8000-000000000001";
const SHARED: &str = "shared";
const WAIT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Output(Mutex<Vec<Value>>, Notify);

impl WsSender for Output {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        if let WsFrame::Text(text) = frame {
            self.0
                .lock()
                .expect("frames")
                .push(serde_json::from_str(&text).expect("JSON frame"));
            self.1.notify_one();
        }
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

impl Output {
    fn take(&self) -> Vec<Value> {
        std::mem::take(&mut *self.0.lock().expect("frames"))
    }

    async fn wait_for_done(&self) {
        tokio::time::timeout(WAIT, async {
            loop {
                if self
                    .0
                    .lock()
                    .expect("frames")
                    .iter()
                    .any(|frame| frame["done"] == true)
                {
                    return;
                }
                self.1.notified().await;
            }
        })
        .await
        .expect("done frame");
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Prepared(String),
    Dropped(String),
    Ended(TurnIdentity, TurnEnd),
}

#[derive(Default)]
struct FakeHost {
    events: Mutex<Vec<Event>>,
    unavailable: Mutex<Option<String>>,
    started: Notify,
    ended: Notify,
    finish: Notify,
    live_model: Option<String>,
}

impl FakeHost {
    fn events(&self) -> Vec<Event> {
        std::mem::take(&mut *self.events.lock().expect("events"))
    }

    fn push(&self, event: Event) {
        self.events.lock().expect("events").push(event);
    }
}

struct BlockedStream<'a>(&'a FakeHost, &'a str);

impl Drop for BlockedStream<'_> {
    fn drop(&mut self) {
        self.0.push(Event::Dropped(self.1.to_owned()));
    }
}

impl TurnHost for FakeHost {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        _session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move {
            let unavailable = self.unavailable.lock().expect("owner availability");
            Ok((unavailable.as_deref() != Some(conversation)).then(|| target(conversation)))
        })
    }

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            self.push(Event::Prepared(request.request_id.clone()));
            if request.request_id == "refused-start" {
                return Err("scripted first preparation failure".into());
            }
            Ok(TurnSession {
                config: LiveConfig {
                    mode: ChatMode::Plan,
                    provider: Some(request.provider.clone().unwrap_or_else(|| "claude".into())),
                    agent_name: Some("default".into()),
                    ..LiveConfig::default()
                },
                message_id: "fixture-message".into(),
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
            if request.content == "block" {
                let _stream = BlockedStream(self, &request.request_id);
                self.started.notify_one();
                std::future::pending::<()>().await;
            }
            if request.content == "wait-to-finish" {
                self.started.notify_one();
                self.finish.notified().await;
            }
            output
                .chunk(TurnChunk {
                    content: "hello from the fake agent".into(),
                    content_blocks: Vec::new(),
                })
                .await
                .map_err(|_| TurnStreamError::OutputClosed)?;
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
        target: &'a TurnIdentity,
        reason: TurnEnd,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.push(Event::Ended(target.clone(), reason));
            self.ended.notify_one();
            Ok(())
        })
    }

    fn live_model(&self, _target: &TurnIdentity) -> Option<String> {
        self.live_model.clone()
    }
}

#[derive(Default)]
struct SpeechLog(Mutex<Vec<String>>);

impl ChatSpeech for SpeechLog {
    fn last_web_chat_released(&self) {
        self.0
            .lock()
            .expect("speech")
            .push("last web chat released".into());
    }

    fn set_speech<'a>(
        &'a self,
        _connection: WsConnectionId,
        _session_id: &'a str,
        _enabled: bool,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move { self.0.lock().expect("speech").push("set".into()) })
    }

    fn final_reply<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _reply_id: &'a str,
        _text: &'a str,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move { self.0.lock().expect("speech").push("reply".into()) })
    }

    fn stop<'a>(&'a self, _session_id: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.0.lock().expect("speech").push("stop".into()) })
    }
}

fn target(conversation: &str) -> TurnIdentity {
    TurnIdentity {
        conversation_id: conversation.into(),
        project_id: PROJECT.into(),
        session_id: SESSION.into(),
    }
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

fn admitted() -> Caller {
    confined(PROJECT, Some(SESSION))
}

fn caller_turn(request: &str, content: &str) -> CallerTurn {
    CallerTurn {
        conversation_id: SHARED.into(),
        request_id: request.into(),
        content: content.into(),
        ..CallerTurn::default()
    }
}

fn runtime(host: &Arc<FakeHost>) -> ChatRuntime {
    ChatRuntime::default().with_turn_host(host.clone())
}

fn web_connection() -> (WsConnection, Arc<Output>) {
    let output = Arc::new(Output::default());
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller: admitted(),
        sender: output.clone(),
    };
    (connection, output)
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

async fn started(host: &FakeHost) {
    tokio::time::timeout(WAIT, host.started.notified())
        .await
        .expect("stream running");
}

async fn finished_turn(runtime: &ChatRuntime, request: &str) {
    let sink = Arc::new(Output::default());
    let end = runtime
        .run_caller_turn(&admitted(), caller_turn(request, "hello"), sink)
        .await
        .expect("sink open");
    assert_eq!(end, CallerTurnEnd::Finished);
}

#[tokio::test]
async fn caller_turn_streams_web_frames_through_the_sink_and_finishes() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let sink = Arc::new(Output::default());
    let end = runtime
        .run_caller_turn(&admitted(), caller_turn("first", "hello"), sink.clone())
        .await
        .expect("sink open");
    assert_eq!(end, CallerTurnEnd::Finished);
    let frames = sink.take();
    let types: Vec<_> = frames.iter().map(|frame| frame["type"].clone()).collect();
    assert_eq!(
        types,
        [
            "tts_status",
            "mode_changed",
            "session_info",
            "chat_stream",
            "chat_stream"
        ]
    );
    let done = frames.last().expect("done frame");
    assert_eq!(done["done"], true);
    assert_eq!(done["request_id"], "first");
    assert_eq!(frames[3]["content"], "hello from the fake agent");
    assert_eq!(host.events(), [Event::Prepared("first".into())]);
    assert_eq!(
        runtime.live_configuration(SHARED).map(|config| config.mode),
        Some(ChatMode::Plan)
    );
}

#[tokio::test]
async fn refused_caller_turns_get_an_error_frame_and_never_prepare() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let refusals = [
        (
            confined("other-project", None),
            caller_turn("project", "hello"),
        ),
        (
            confined(PROJECT, Some("other-session")),
            caller_turn("session", "hello"),
        ),
        (
            admitted(),
            CallerTurn {
                project_id: Some("other-project".into()),
                ..caller_turn("selector", "hello")
            },
        ),
        (
            admitted(),
            CallerTurn {
                provider: Some("unknown".into()),
                ..caller_turn("provider", "hello")
            },
        ),
        (admitted(), caller_turn("blank", "  ")),
    ];
    for (caller, turn) in refusals {
        let request = turn.request_id.clone();
        let sink = Arc::new(Output::default());
        let end = runtime
            .run_caller_turn(&caller, turn, sink.clone())
            .await
            .expect("sink open");
        assert_eq!(end, CallerTurnEnd::Finished, "{request}");
        let frames = sink.take();
        assert_eq!(frames.len(), 1, "{request}");
        assert_eq!(frames[0]["type"], "error", "{request}");
        assert_eq!(frames[0]["request_id"], request.as_str());
    }
    assert!(host.events().is_empty());
    assert_eq!(runtime.live_configuration(SHARED), None);
}

#[tokio::test]
async fn web_stop_interrupts_a_caller_turn() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let (connection, _) = web_connection();
    let sink = Arc::new(Output::default());
    let caller = admitted();
    let (end, ()) = tokio::join!(
        runtime.run_caller_turn(&caller, caller_turn("old", "block"), sink.clone()),
        async {
            started(&host).await;
            dispatch(
                &runtime,
                &connection,
                json!({"type":"stop_chat", "conversation_id":SHARED}),
            )
            .await;
        }
    );
    assert_eq!(end.expect("sink open"), CallerTurnEnd::Interrupted);
    assert!(sink.take().iter().all(|frame| frame["done"] != true));
    assert_eq!(
        host.events(),
        [
            Event::Prepared("old".into()),
            Event::Dropped("old".into()),
            Event::Ended(target(SHARED), TurnEnd::Stop),
        ]
    );
}

#[tokio::test]
async fn a_web_turn_supersedes_a_caller_turn() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let (connection, output) = web_connection();
    let caller = admitted();
    let (end, ()) = tokio::join!(
        runtime.run_caller_turn(
            &caller,
            caller_turn("old", "block"),
            Arc::new(Output::default())
        ),
        async {
            started(&host).await;
            dispatch(
                &runtime,
                &connection,
                json!({"type":"chat_message", "conversation_id":SHARED, "request_id":"new", "content":"hello"}),
            )
            .await;
            output.wait_for_done().await;
        }
    );
    assert_eq!(end.expect("sink open"), CallerTurnEnd::Interrupted);
    assert_eq!(
        host.events(),
        [
            Event::Prepared("old".into()),
            Event::Dropped("old".into()),
            Event::Ended(target(SHARED), TurnEnd::Superseded),
            Event::Prepared("new".into()),
        ]
    );
}

#[tokio::test]
async fn a_caller_turn_supersedes_a_running_caller_turn() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let caller = admitted();
    let (old, new) = tokio::join!(
        runtime.run_caller_turn(
            &caller,
            caller_turn("old", "block"),
            Arc::new(Output::default())
        ),
        async {
            started(&host).await;
            runtime
                .run_caller_turn(
                    &admitted(),
                    caller_turn("new", "hello"),
                    Arc::new(Output::default()),
                )
                .await
        }
    );
    assert_eq!(old.expect("sink open"), CallerTurnEnd::Interrupted);
    assert_eq!(new.expect("sink open"), CallerTurnEnd::Finished);
    assert_eq!(
        host.events(),
        [
            Event::Prepared("old".into()),
            Event::Dropped("old".into()),
            Event::Ended(target(SHARED), TurnEnd::Superseded),
            Event::Prepared("new".into()),
        ]
    );
}

#[tokio::test]
async fn dropping_the_caller_future_stops_its_turn() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let caller = admitted();
    tokio::select! {
        _ = runtime.run_caller_turn(&caller, caller_turn("old", "block"), Arc::new(Output::default())) => {
            panic!("blocked turn ended");
        }
        () = started(&host) => {}
    }
    tokio::time::timeout(WAIT, host.ended.notified())
        .await
        .expect("dropped turn ended");
    assert_eq!(
        host.events(),
        [
            Event::Prepared("old".into()),
            Event::Dropped("old".into()),
            Event::Ended(target(SHARED), TurnEnd::Stop),
        ]
    );
    finished_turn(&runtime, "after").await;
    assert_eq!(host.events(), [Event::Prepared("after".into())]);
}

#[tokio::test]
async fn dropping_a_superseded_caller_future_leaves_its_successor_running() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let (connection, output) = web_connection();
    let caller = admitted();
    let mut old = Box::pin(runtime.run_caller_turn(
        &caller,
        caller_turn("old", "block"),
        Arc::new(Output::default()),
    ));
    tokio::select! {
        _ = &mut old => panic!("blocked turn ended"),
        () = started(&host) => {}
    }
    dispatch(
        &runtime,
        &connection,
        json!({"type":"chat_message", "conversation_id":SHARED, "request_id":"new", "content":"wait-to-finish"}),
    )
    .await;
    started(&host).await;
    tokio::time::timeout(WAIT, host.ended.notified())
        .await
        .expect("superseded caller ended");
    drop(old);
    tokio::task::yield_now().await;
    assert_eq!(
        host.events(),
        [
            Event::Prepared("old".into()),
            Event::Dropped("old".into()),
            Event::Ended(target(SHARED), TurnEnd::Superseded),
            Event::Prepared("new".into()),
        ]
    );
    host.finish.notify_one();
    tokio::select! {
        biased;
        () = host.ended.notified() => panic!("successor was stopped: {:?}", host.events()),
        () = output.wait_for_done() => {}
    }
    assert!(output.take().iter().any(|frame| {
        frame["request_id"] == "new" && frame["done"] == true && frame["interrupted"] != true
    }));
    assert!(host.events().is_empty());
}

#[tokio::test]
async fn a_successor_right_after_a_drop_is_prepared_after_the_dropped_turn_ends() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let caller = admitted();
    tokio::select! {
        _ = runtime.run_caller_turn(&caller, caller_turn("old", "block"), Arc::new(Output::default())) => {
            panic!("blocked turn ended");
        }
        () = started(&host) => {}
    }
    finished_turn(&runtime, "new").await;
    let events = host.events();
    assert_eq!(events.len(), 4, "{events:?}");
    assert_eq!(
        events[..2],
        [Event::Prepared("old".into()), Event::Dropped("old".into())]
    );
    assert!(
        matches!(
            &events[2],
            Event::Ended(ended, TurnEnd::Stop | TurnEnd::Superseded) if *ended == target(SHARED)
        ),
        "{events:?}"
    );
    assert_eq!(events[3], Event::Prepared("new".into()));
}

#[tokio::test]
async fn an_implicit_web_stop_leaves_a_caller_turn_running() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let (connection, _) = web_connection();
    let caller = admitted();
    let mut turn = Box::pin(runtime.run_caller_turn(
        &caller,
        caller_turn("old", "block"),
        Arc::new(Output::default()),
    ));
    tokio::select! {
        _ = &mut turn => panic!("blocked turn ended"),
        () = started(&host) => {}
    }
    dispatch(&runtime, &connection, json!({"type":"stop_chat"})).await;
    assert_eq!(host.events(), [Event::Prepared("old".into())]);
    let (end, ()) = tokio::join!(
        turn,
        dispatch(
            &runtime,
            &connection,
            json!({"type":"stop_chat", "conversation_id":SHARED}),
        )
    );
    assert_eq!(end.expect("sink open"), CallerTurnEnd::Interrupted);
    assert_eq!(
        host.events(),
        [
            Event::Dropped("old".into()),
            Event::Ended(target(SHARED), TurnEnd::Stop),
        ]
    );
}

#[tokio::test]
async fn caller_turns_make_no_speech_calls() {
    let host = Arc::new(FakeHost::default());
    let speech = Arc::new(SpeechLog::default());
    let runtime = runtime(&host).with_speech(speech.clone());
    finished_turn(&runtime, "first").await;
    assert_eq!(host.events(), [Event::Prepared("first".into())]);
    assert!(speech.0.lock().expect("speech").is_empty());
}

#[tokio::test]
async fn voice_turn_cannot_use_an_admission_from_before_same_session_replacement() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let (connection, output) = web_connection();
    let live = || gobby_chat::ws_heartbeat::LiveConversation {
        project_id: PROJECT.into(),
        session_id: SESSION.into(),
        last_activity: chrono::Utc::now(),
    };
    runtime.register_conversation(SHARED.into(), live());
    dispatch(
        &runtime,
        &connection,
        json!({
            "type": "heartbeat", "conversation_id": SHARED,
        }),
    )
    .await;
    let recording = runtime
        .capture_voice_admission(&connection, Some(SHARED))
        .expect("voice admitted to the bound chat");

    dispatch(
        &runtime,
        &connection,
        json!({
            "type": "clear_chat", "conversation_id": SHARED, "session_id": SESSION,
        }),
    )
    .await;
    let cleared = output.take();
    assert_eq!(cleared[0]["type"], "chat_cleared");
    runtime.register_conversation(SHARED.into(), live());
    dispatch(
        &runtime,
        &connection,
        json!({
            "type": "heartbeat", "conversation_id": SHARED,
        }),
    )
    .await;
    assert_eq!(
        host.events(),
        [Event::Ended(target(SHARED), TurnEnd::Clear)]
    );
    runtime
        .submit_voice_transcript(
            &connection,
            &recording,
            json!({
                "type": "chat_message", "conversation_id": SHARED, "session_id": SESSION,
                "project_id": PROJECT, "request_id": "stale-voice", "content": "stale speech",
            }),
        )
        .await
        .expect("sent chat refusal");

    let refused = output.take();
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0]["type"], "error");
    assert_eq!(refused[0]["request_id"], "stale-voice");
    assert!(host.events().is_empty());

    let recording = runtime
        .capture_voice_admission(&connection, Some(SHARED))
        .expect("voice admitted to the replacement");
    dispatch(
        &runtime,
        &connection,
        json!({ "type": "heartbeat", "conversation_id": SHARED }),
    )
    .await;
    runtime
        .submit_voice_transcript(
            &connection,
            &recording,
            json!({
                "type": "chat_message", "conversation_id": SHARED, "session_id": SESSION,
                "project_id": PROJECT, "request_id": "fresh-voice", "content": "current speech",
            }),
        )
        .await
        .expect("submitted current transcript");
    output.wait_for_done().await;
    assert_eq!(host.events(), [Event::Prepared("fresh-voice".into())]);
}

#[derive(Default)]
struct HeldSpeechStop {
    stopping: Notify,
    resume: Notify,
}

impl ChatSpeech for HeldSpeechStop {
    fn last_web_chat_released(&self) {}

    fn set_speech<'a>(&'a self, _: WsConnectionId, _: &'a str, _: bool) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }

    fn final_reply<'a>(&'a self, _: &'a TurnIdentity, _: &'a str, _: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }

    fn stop<'a>(&'a self, _: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.stopping.notify_one();
            self.resume.notified().await;
        })
    }
}

#[tokio::test]
async fn voice_turn_is_refused_when_its_admission_is_replaced_before_reservation() {
    let host = Arc::new(FakeHost::default());
    let speech = Arc::new(HeldSpeechStop::default());
    let runtime = runtime(&host).with_speech(speech.clone());
    let (connection, output) = web_connection();
    runtime.connected(&connection).await.expect("connected");
    assert!(runtime.bind_voice_chat(&connection, SHARED).await.is_some());
    let older = runtime
        .capture_voice_admission(&connection, Some(SHARED))
        .expect("first recording admitted");

    // The turn passes its first admission check, then waits while speech stops.
    let (submitted, newer) = tokio::join!(
        runtime.submit_voice_transcript(
            &connection,
            &older,
            json!({ "request_id": "older-voice", "content": "older speech" }),
        ),
        async {
            tokio::time::timeout(WAIT, speech.stopping.notified())
                .await
                .expect("turn reached the speech stop");
            let newer = runtime
                .capture_voice_admission(&connection, Some(SHARED))
                .expect("second recording admitted");
            speech.resume.notify_one();
            newer
        }
    );
    assert!(!submitted.expect("sent chat refusal"));
    let refused = output.take();
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0]["type"], "error");
    assert_eq!(refused[0]["request_id"], "older-voice");
    assert!(host.events().is_empty());

    // The refusal leaves the newer recording admitted.
    speech.resume.notify_one();
    assert!(
        runtime
            .submit_voice_transcript(
                &connection,
                &newer,
                json!({ "request_id": "newer-voice", "content": "newer speech" }),
            )
            .await
            .expect("submitted newer transcript")
    );
    output.wait_for_done().await;
    assert_eq!(host.events(), [Event::Prepared("newer-voice".into())]);
}

#[tokio::test]
async fn a_verified_socket_can_start_a_stored_chat_with_its_first_voice_turn() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let (connection, output) = web_connection();
    assert!(runtime.bind_voice_chat(&connection, SHARED).await.is_none());
    runtime.connected(&connection).await.expect("connected");
    let selected = runtime
        .bind_voice_chat(&connection, SHARED)
        .await
        .expect("stored chat resolved through the turn owner");
    assert_eq!(selected, target(SHARED));
    let recording = runtime
        .capture_voice_admission(&connection, Some(SHARED))
        .expect("voice admitted to the stored chat");
    runtime
        .submit_voice_transcript(
            &connection,
            &recording,
            json!({ "request_id": "first-voice", "content": "first voice turn" }),
        )
        .await
        .expect("completed voice admission");
    output.wait_for_done().await;
}

#[tokio::test]
async fn a_stored_voice_prefill_does_not_authorize_controls_or_rebind_the_socket() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let (connection, _) = web_connection();
    runtime.connected(&connection).await.expect("connected");
    assert_eq!(
        runtime.bind_voice_chat(&connection, SHARED).await,
        Some(target(SHARED))
    );
    assert!(
        runtime
            .bind_voice_chat(&connection, "other")
            .await
            .is_none()
    );
    assert!(
        runtime
            .voice_chat_target(&connection, Some(SHARED))
            .is_none()
    );
    assert!(
        runtime
            .capture_voice_admission(&connection, Some(SHARED))
            .is_some()
    );
}

#[tokio::test]
async fn an_owner_refusal_retires_a_cached_voice_prefill() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let (connection, _) = web_connection();
    runtime.connected(&connection).await.expect("connected");
    assert!(runtime.bind_voice_chat(&connection, SHARED).await.is_some());
    *host.unavailable.lock().expect("owner availability") = Some(SHARED.into());
    assert!(runtime.bind_voice_chat(&connection, SHARED).await.is_none());
    assert!(
        runtime
            .capture_voice_admission(&connection, Some(SHARED))
            .is_none()
    );
}

#[tokio::test]
async fn voice_broadcast_requires_a_live_binding_to_the_exact_target() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let (connection, output) = web_connection();
    runtime.connected(&connection).await.expect("connected");
    let target = runtime
        .bind_voice_chat(&connection, SHARED)
        .await
        .expect("stored target");
    assert!(!runtime.voice_broadcast_recipient(connection.id, &target));
    let admission = runtime
        .capture_voice_admission(&connection, Some(SHARED))
        .expect("first audio admission");
    assert!(
        runtime
            .submit_voice_transcript(
                &connection,
                &admission,
                json!({
                    "request_id": "first-voice", "content": "first voice turn",
                })
            )
            .await
            .expect("submitted")
    );
    output.wait_for_done().await;
    assert!(runtime.voice_broadcast_recipient(connection.id, &target));
    assert!(!runtime.voice_broadcast_recipient(
        connection.id,
        &TurnIdentity {
            project_id: "other-project".into(),
            ..target
        }
    ));
}

#[tokio::test]
async fn clearing_and_deleting_the_last_web_chat_retires_speech_with_caller_chat_open() {
    let host = Arc::new(FakeHost::default());
    let speech = Arc::new(SpeechLog::default());
    let runtime = runtime(&host).with_speech(speech.clone());
    finished_turn(&runtime, "caller").await;
    let (connection, output) = web_connection();
    runtime.connected(&connection).await.expect("connected");
    for conversation in ["web-a", "web-b"] {
        runtime.handle(&connection, "chat_message", json!({
            "conversation_id": conversation, "content": "web chat", "request_id": conversation,
        })).await.expect("web message");
        output.wait_for_done().await;
        output.take();
    }
    runtime
        .handle(
            &connection,
            "clear_chat",
            json!({"conversation_id": "web-a"}),
        )
        .await
        .expect("clear");
    assert!(
        !speech
            .0
            .lock()
            .expect("speech")
            .iter()
            .any(|event| event == "last web chat released")
    );
    runtime
        .handle(
            &connection,
            "delete_chat",
            json!({"conversation_id": "web-b"}),
        )
        .await
        .expect("delete");
    assert_eq!(
        speech
            .0
            .lock()
            .expect("speech")
            .iter()
            .filter(|event| *event == "last web chat released")
            .count(),
        1
    );
    assert!(runtime.live_configuration(SHARED).is_some());
}

#[tokio::test]
async fn a_failed_first_start_does_not_keep_models_loaded_after_idle_chat_cleanup() {
    let host = Arc::new(FakeHost::default());
    let speech = Arc::new(SpeechLog::default());
    let runtime = runtime(&host).with_speech(speech.clone());
    let now = chrono::Utc::now();
    runtime.register_conversation(
        "live-web".into(),
        LiveConversation {
            project_id: PROJECT.into(),
            session_id: SESSION.into(),
            last_activity: now - chrono::TimeDelta::hours(1),
        },
    );
    let (connection, output) = web_connection();
    runtime.connected(&connection).await.expect("connected");
    runtime.handle(&connection, "chat_message", json!({
        "conversation_id": "failed-web", "content": "first turn", "request_id": "refused-start",
    })).await.expect("web message");
    tokio::time::timeout(WAIT, async {
        loop {
            if output
                .take()
                .iter()
                .any(|frame| frame["type"] == "chat_error")
            {
                break;
            }
            output.1.notified().await;
        }
    })
    .await
    .expect("preparation error");
    assert!(runtime.conversation("failed-web").is_none());
    runtime.sweep_idle(now).await;
    assert!(runtime.conversation("live-web").is_none());
    assert!(runtime.web_chat_idle());
    assert!(
        speech
            .0
            .lock()
            .expect("speech")
            .iter()
            .any(|event| event == "last web chat released")
    );
}

#[tokio::test]
async fn reset_ends_the_live_session_once() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    assert_eq!(
        runtime.reset_caller_conversation(&admitted(), SHARED).await,
        Ok(false)
    );
    finished_turn(&runtime, "first").await;
    host.events();
    assert!(
        runtime
            .reset_caller_conversation(&confined("other-project", None), SHARED)
            .await
            .is_err()
    );
    assert!(runtime.live_configuration(SHARED).is_some());
    assert_eq!(
        runtime.reset_caller_conversation(&admitted(), SHARED).await,
        Ok(true)
    );
    assert_eq!(
        host.events(),
        [Event::Ended(target(SHARED), TurnEnd::Reset)]
    );
    assert_eq!(runtime.live_configuration(SHARED), None);
    assert_eq!(
        runtime.reset_caller_conversation(&admitted(), SHARED).await,
        Ok(false)
    );
    assert!(host.events().is_empty());
}

#[tokio::test]
async fn configure_sets_pending_context_and_resets_only_on_change() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let caller = admitted();
    runtime
        .configure_caller_conversation(&caller, "idle", "accept_edits", "agent-a", PROJECT)
        .await
        .expect("configured");
    let pending = runtime.pending_configuration("idle").expect("pending");
    assert_eq!(pending.mode.as_deref(), Some("normal"));
    assert_eq!(pending.agent_name.as_deref(), Some("agent-a"));
    assert_eq!(pending.project_id.as_deref(), Some(PROJECT));
    for (conversation, mode, project) in [
        ("bogus", "bogus", PROJECT),
        ("foreign", "normal", "other-project"),
    ] {
        assert!(
            runtime
                .configure_caller_conversation(&caller, conversation, mode, "agent-a", project)
                .await
                .is_err(),
            "{conversation}"
        );
        assert_eq!(runtime.pending_configuration(conversation), None);
    }
    finished_turn(&runtime, "first").await;
    host.events();
    runtime
        .configure_caller_conversation(&caller, SHARED, "plan", "default", PROJECT)
        .await
        .expect("unchanged");
    assert!(host.events().is_empty());
    assert!(runtime.live_configuration(SHARED).is_some());
    assert_eq!(runtime.pending_configuration(SHARED), None);
    runtime
        .configure_caller_conversation(&caller, SHARED, "bypass", "default", PROJECT)
        .await
        .expect("changed");
    assert_eq!(
        host.events(),
        [Event::Ended(target(SHARED), TurnEnd::Reset)]
    );
    assert_eq!(runtime.live_configuration(SHARED), None);
    let pending = runtime.pending_configuration(SHARED).expect("pending");
    assert_eq!(pending.mode.as_deref(), Some("bypass"));
    assert_eq!(pending.agent_name.as_deref(), Some("default"));
}

#[tokio::test]
async fn binding_prefers_the_live_session_then_the_request_then_the_configured_default() {
    let host = Arc::new(FakeHost::default());
    let runtime = runtime(&host);
    let caller = admitted();
    let binding =
        |provider: Option<&str>, model: Option<&str>, configured: Option<(&str, Option<&str>)>| {
            runtime.resolve_caller_binding(&caller, SHARED, provider, model, configured)
        };
    assert_eq!(binding(None, None, None), ("claude".into(), None));
    assert_eq!(
        binding(Some(" Codex "), Some(" m1 "), Some(("grok", Some("g1")))),
        ("codex".into(), Some("m1".into()))
    );
    assert_eq!(
        binding(Some("inherit"), None, Some(("grok", Some("g1")))),
        ("grok".into(), Some("g1".into()))
    );
    assert_eq!(
        binding(Some("unknown"), Some("m2"), Some(("grok", Some("g1")))),
        ("grok".into(), Some("m2".into()))
    );
    assert_eq!(
        binding(Some("codex"), Some("  "), None),
        ("codex".into(), None)
    );
    finished_turn(&runtime, "first").await;
    assert_eq!(
        binding(Some("codex"), Some("m1"), Some(("claude", Some("c1")))),
        ("claude".into(), Some("c1".into()))
    );
    assert_eq!(
        binding(None, None, Some(("grok", Some("g1")))),
        ("claude".into(), None)
    );
    assert_eq!(
        runtime.resolve_caller_binding(
            &confined("other-project", None),
            SHARED,
            Some("codex"),
            Some("m1"),
            Some(("claude", Some("c1"))),
        ),
        ("codex".into(), Some("m1".into())),
        "a foreign caller never reads the live binding"
    );
    let host = Arc::new(FakeHost {
        live_model: Some("live-model".into()),
        ..FakeHost::default()
    });
    let runtime = self::runtime(&host);
    finished_turn(&runtime, "first").await;
    assert_eq!(
        runtime.resolve_caller_binding(
            &admitted(),
            SHARED,
            Some("codex"),
            None,
            Some(("claude", Some("c1")))
        ),
        ("claude".into(), Some("live-model".into()))
    );
}
