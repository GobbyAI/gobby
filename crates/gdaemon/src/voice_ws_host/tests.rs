use std::sync::{Arc, Mutex};

use chrono::Utc;
use gobby_chat::ws_heartbeat::LiveConversation;
use gobby_chat::ws_observe::{
    CliDelivery, CliMessage, CliReceipt, ContinueRequest, ContinuedSession, ObservationBinding,
    ObserveError, ObserveMetadata, ObservedSession,
};
use gobby_core::admission::{AgentClaims, Caller};
use gobby_core::family::websocket::{
    WsClaim, WsConnectionId, WsFrame, WsLifecyclePort, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use gobby_voice::VoiceService;
use gobby_voice::attached::AttachedSpeech;
use gobby_voice::stt::{SttEngine, SttError, TranscribeRequest, Transcription};
use gobby_voice::ws::VoiceWs;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::*;
use crate::websocket::broker::ConnectionId;
use crate::websocket::subscriptions::EntryMode;

struct Sink;

impl WsSender for Sink {
    fn send(&self, _frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

fn socket(id: u64) -> WsConnection {
    WsConnection {
        id: WsConnectionId::new(id),
        caller: Caller::Browser {
            user_id: "reader".into(),
        },
        sender: Arc::new(Sink),
    }
}

const CHAT: &str = "conversation";
const PROJECT: &str = "project";
const SESSION: &str = "stored-session";
const OTHER_CHAT: &str = "other-conversation";

async fn bound_chat() -> (ChatRuntime, WsConnection) {
    let chat = ChatRuntime::default();
    let connection = socket(1);
    for (id, session_id) in [(CHAT, SESSION), (OTHER_CHAT, "other-stored-session")] {
        chat.register_conversation(
            id.into(),
            LiveConversation {
                project_id: PROJECT.into(),
                session_id: session_id.into(),
                last_activity: Utc::now(),
            },
        );
    }
    chat.handle(&connection, "heartbeat", json!({ "conversation_id": CHAT }))
        .await
        .expect("heartbeat");
    (chat, connection)
}

#[tokio::test]
async fn voice_status_broker_delivers_only_to_the_verified_chat_scope() {
    let (chat, connection) = bound_chat().await;
    let (sent, mut heard) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let sink = futures_util::sink::unfold(sent, |sent, frame| async move {
        sent.send(frame).expect("test receiver is live");
        Ok::<_, std::convert::Infallible>(sent)
    });
    let broker = BroadcastBroker::default();
    let registration = broker
        .register(ConnectionId::new(1), EntryMode::Direct, false, sink, || {})
        .expect("test registration");
    let (_config, config) = watch::channel(ConfigEpoch::unpublished());
    let voice = NativeVoiceWsHost::new(
        Arc::new(chat),
        None,
        Arc::new(ScriptedModels::default()),
        broker.clone(),
        config,
        4096,
    );
    let target = voice
        .resolve(&connection, Some(CHAT))
        .await
        .expect("live chat target");
    let wrong = VoiceTarget {
        conversation_id: target.conversation_id.clone(),
        project_id: "foreign-project".into(),
        session_id: target.session_id.clone(),
        attached_session_id: None,
    };
    voice
        .broadcast_to_conversation(&wrong, json!({ "marker": "foreign" }))
        .await;
    voice
        .broadcast_to_conversation(&target, json!({ "marker": "admitted" }))
        .await;
    let frame = tokio::time::timeout(Duration::from_secs(2), heard.recv())
        .await
        .expect("broker delivered verified status")
        .expect("status frame");
    let Message::Text(frame) = frame else {
        panic!("expected status JSON")
    };
    assert_eq!(
        serde_json::from_str::<Value>(&frame).expect("JSON"),
        json!({ "marker": "admitted" })
    );
    broker.disconnect(&registration);
}

#[derive(Default)]
struct AttachedTerminal(Mutex<Vec<(String, String)>>);

impl ObserveHost for AttachedTerminal {
    fn session<'a>(
        &'a self,
        _: &'a Caller,
        id: &'a str,
    ) -> BoxFut<'a, Result<Option<ObservedSession>, ObserveError>> {
        Box::pin(async move {
            Ok((id == SESSION).then(|| ObservedSession {
                project_id: PROJECT.into(),
                session_type: ObservedSessionType::Terminal,
                external_id: None,
                locally_owned: true,
                metadata: ObserveMetadata::default(),
            }))
        })
    }

    fn bind<'a>(
        &'a self,
        _: &'a Caller,
        _: WsConnectionId,
        _: Option<&'a ObservationBinding>,
        _: Option<&'a ObservationBinding>,
    ) -> BoxFut<'a, Result<(), ObserveError>> {
        Box::pin(async { Ok(()) })
    }

    fn unbind_connection(&self, _: WsConnectionId) {}

    fn resume_blocked<'a>(
        &'a self,
        _: &'a Caller,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, ObserveError>> {
        panic!("unexpected resume check")
    }

    fn release_source<'a>(
        &'a self,
        _: &'a Caller,
        _: &'a str,
    ) -> BoxFut<'a, Result<(), ObserveError>> {
        panic!("unexpected source release")
    }

    fn continue_session<'a>(
        &'a self,
        _: &'a Caller,
        _: ContinueRequest<'a>,
    ) -> BoxFut<'a, Result<ContinuedSession, ObserveError>> {
        panic!("unexpected chat continuation")
    }

    fn prepare_cli_attachments<'a>(
        &'a self,
        _: &'a Caller,
        _: &'a str,
        content: &'a str,
        attachments: &'a [Value],
    ) -> BoxFut<'a, Result<String, ObserveError>> {
        Box::pin(async move {
            assert!(attachments.is_empty());
            Ok(content.into())
        })
    }

    fn send_cli<'a>(
        &'a self,
        _: &'a Caller,
        message: CliMessage<'a>,
    ) -> BoxFut<'a, Result<CliReceipt, ObserveError>> {
        Box::pin(async move {
            self.0
                .lock()
                .expect("deliveries")
                .push((message.session_id.into(), message.content.into()));
            Ok(CliReceipt {
                message_id: "input".into(),
                delivery: CliDelivery::Queued,
            })
        })
    }
}

#[tokio::test]
async fn attached_voice_uses_verified_observation_for_cli_and_broker_delivery() {
    let terminal = Arc::new(AttachedTerminal::default());
    let chat = Arc::new(ChatRuntime::default().with_observe_host(terminal.clone()));
    let connection = socket(1);
    chat.connected(&connection).await.expect("connected");
    chat.handle(
        &connection,
        "attach_to_session",
        json!({"session_id": SESSION}),
    )
    .await
    .expect("attached");
    let (sent, mut heard) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let sink = futures_util::sink::unfold(sent, |sent, frame| async move {
        sent.send(frame).expect("test receiver is live");
        Ok::<_, std::convert::Infallible>(sent)
    });
    let broker = BroadcastBroker::default();
    let registration = broker
        .register(ConnectionId::new(1), EntryMode::Direct, false, sink, || {})
        .expect("test registration");
    let (_config, config) = watch::channel(ConfigEpoch::unpublished());
    let voice = NativeVoiceWsHost::new(
        chat,
        Some(terminal.clone()),
        Arc::new(ScriptedModels::default()),
        broker.clone(),
        config,
        4096,
    );
    let target = voice
        .resolve_audio(&connection, Some(SESSION))
        .await
        .expect("attached target");
    assert_eq!(
        target.target().attached_session_id.as_deref(),
        Some(SESSION)
    );
    assert!(
        voice
            .submit_audio(
                &connection,
                &target,
                VoiceDestination::AttachedSession {
                    session_id: SESSION
                },
                "request",
                "say this",
                false
            )
            .await
            .expect("submitted")
    );
    assert_eq!(
        *terminal.0.lock().expect("deliveries"),
        [(SESSION.to_owned(), "say this".to_owned())]
    );
    let wrong = VoiceTarget {
        project_id: "foreign-project".into(),
        ..voice
            .resolve(&connection, Some(SESSION))
            .await
            .expect("attached target")
    };
    voice
        .broadcast_to_conversation(&wrong, json!({"marker": "foreign"}))
        .await;
    voice
        .broadcast_to_conversation(target.target(), json!({"marker": "terminal"}))
        .await;
    let frame = tokio::time::timeout(Duration::from_secs(2), heard.recv())
        .await
        .expect("broker delivery")
        .expect("frame");
    let Message::Text(frame) = frame else {
        panic!("expected status JSON")
    };
    assert_eq!(
        serde_json::from_str::<Value>(&frame).expect("JSON"),
        json!({"marker": "terminal"})
    );
    broker.disconnect(&registration);
}

#[tokio::test]
async fn voice_uses_the_session_resolved_by_chat_ingress() {
    let (chat, connection) = bound_chat().await;
    let expected = VoiceTarget {
        conversation_id: CHAT.into(),
        project_id: PROJECT.into(),
        session_id: SESSION.into(),
        attached_session_id: None,
    };
    assert_eq!(
        resolve_chat_target(&chat, &connection, Some(CHAT)),
        Some(expected)
    );
    assert_eq!(
        resolve_chat_target(&chat, &connection, None)
            .expect("verified connection binding")
            .session_id,
        SESSION
    );
}

#[tokio::test]
async fn voice_payload_cannot_replace_or_create_a_chat_binding() {
    let (chat, connection) = bound_chat().await;
    assert_eq!(
        resolve_chat_target(&chat, &connection, Some(CHAT))
            .expect("bound conversation can be selected")
            .session_id,
        SESSION
    );
    assert!(resolve_chat_target(&chat, &connection, Some(OTHER_CHAT)).is_none());
    assert!(resolve_chat_target(&chat, &connection, Some(SESSION)).is_none());
    assert!(resolve_chat_target(&chat, &socket(2), Some(CHAT)).is_none());
}

#[derive(Default)]
struct Ingress {
    calls: Mutex<Vec<(WsConnectionId, &'static str, Value)>>,
    refuse: bool,
}

impl WsClaimPort for Ingress {
    fn claims(&self) -> &'static [WsClaim] {
        &[]
    }

    fn handle<'a>(
        &'a self,
        connection: &'a WsConnection,
        message_type: &'static str,
        frame: Value,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .expect("ingress log")
                .push((connection.id, message_type, frame));
            if self.refuse {
                return Err(WsHandlerError);
            }
            Ok(())
        })
    }
}

#[tokio::test]
async fn voice_submits_exactly_one_chat_message_to_the_resolved_conversation() {
    let (chat, connection) = bound_chat().await;
    let target = resolve_chat_target(&chat, &connection, Some(CHAT)).expect("bound target");
    let ingress = Ingress::default();
    forward_transcript(
        &ingress,
        &connection,
        &target,
        VoiceDestination::Conversation {
            project_id: Some("project"),
        },
        "voice-request",
        "scripted transcript",
    )
    .await
    .expect("forwarded");
    assert_eq!(
        *ingress.calls.lock().expect("ingress log"),
        [(
            connection.id,
            "chat_message",
            json!({
                "type": "chat_message",
                "conversation_id": CHAT,
                "session_id": SESSION,
                "project_id": "project",
                "request_id": "voice-request",
                "content": "scripted transcript",
            }),
        )]
    );
}

#[tokio::test]
async fn voice_sends_the_cli_request_once_and_preserves_an_ingress_refusal() {
    let (chat, connection) = bound_chat().await;
    let target = resolve_chat_target(&chat, &connection, Some(CHAT)).expect("bound target");
    let ingress = Ingress {
        refuse: true,
        ..Ingress::default()
    };
    assert!(
        forward_transcript(
            &ingress,
            &connection,
            &target,
            VoiceDestination::AttachedSession {
                session_id: "requested-terminal",
            },
            "voice-request",
            "scripted transcript",
        )
        .await
        .is_err()
    );
    assert_eq!(
        *ingress.calls.lock().expect("ingress log"),
        [(
            connection.id,
            "send_to_cli_session",
            json!({
                "type": "send_to_cli_session",
                "session_id": "requested-terminal",
                "client_message_id": "voice-request",
                "content": "scripted transcript",
            }),
        )]
    );
}

type Intent = (Option<bool>, Option<bool>);

#[derive(Default)]
struct ScriptedModels {
    prepares: Mutex<Vec<Intent>>,
}

impl VoiceModels for ScriptedModels {
    fn status(&self, want_stt: Option<bool>, want_tts: Option<bool>) -> Map<String, Value> {
        Map::from_iter([
            ("enabled".into(), json!(true)),
            ("voice_loading".into(), json!(want_stt == Some(true))),
            ("voice_ready".into(), json!(want_tts == Some(true))),
        ])
    }

    fn prepare(&self, want_stt: Option<bool>, want_tts: Option<bool>) {
        self.prepares
            .lock()
            .expect("prepare log")
            .push((want_stt, want_tts));
    }

    fn unload(&self) {}
}

#[derive(Default)]
struct RecordingSocket(Mutex<Vec<Value>>);

impl WsSender for RecordingSocket {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let WsFrame::Text(body) = frame else {
            panic!("expected a text frame");
        };
        self.0
            .lock()
            .expect("socket frame log")
            .push(serde_json::from_str(&body).expect("JSON frame"));
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
struct ScriptedTranscriber(Mutex<Vec<Vec<u8>>>);

impl SttEngine for ScriptedTranscriber {
    fn is_available(&self) -> bool {
        true
    }

    fn transcribe<'a>(
        &'a self,
        request: TranscribeRequest<'a>,
    ) -> BoxFut<'a, Result<Transcription, SttError>> {
        self.0
            .lock()
            .expect("transcriber log")
            .push(request.audio.to_vec());
        Box::pin(async move {
            Ok(Transcription {
                text: "scripted transcript".into(),
                segments: Vec::new(),
                language: None,
                task: request.task,
            })
        })
    }
}

#[tokio::test]
async fn native_voice_websocket_uses_scripted_models_and_preserves_the_cli_error() {
    let (chat, original) = bound_chat().await;
    let socket = Arc::new(RecordingSocket::default());
    let connection = WsConnection {
        sender: socket.clone(),
        ..original
    };
    chat.handle(&connection, "heartbeat", json!({ "conversation_id": CHAT }))
        .await
        .expect("bind the recording socket");
    let models = Arc::new(ScriptedModels::default());
    let transcriber = Arc::new(ScriptedTranscriber::default());
    let (_publisher, config) = watch::channel(ConfigEpoch::unpublished());
    let host = Arc::new(NativeVoiceWsHost::new(
        Arc::new(chat),
        None,
        models.clone(),
        BroadcastBroker::default(),
        config,
        64 * 1024,
    ));
    let voice = VoiceWs::new(
        host,
        Arc::new(AttachedSpeech::default()),
        Some(VoiceService::new(Some(transcriber.clone()), None)),
    );

    voice
        .handle(
            &connection,
            "voice_status_request",
            json!({ "request_id": "bound-status" }),
        )
        .await
        .expect("status for the bound socket");
    voice
        .handle(
            &connection,
            "voice_prepare",
            json!({
                "stt_enabled": true,
                "tts_enabled": false,
            }),
        )
        .await
        .expect("prepared");
    assert_eq!(
        *models.prepares.lock().expect("prepare log"),
        [(Some(true), Some(false))]
    );

    voice
        .handle(
            &connection,
            "voice_audio",
            json!({
                "conversation_id": CHAT,
                "audio_data": "YQ==",
                "target_session_id": "unresolved-terminal",
                "request_id": "spoken",
            }),
        )
        .await
        .expect("normal observation error sent on the socket");
    assert_eq!(
        *transcriber.0.lock().expect("transcriber log"),
        [b"a".to_vec()]
    );

    let frames = socket.0.lock().expect("socket frame log");
    assert_eq!(frames.len(), 5);
    assert_eq!(frames[0]["status"], "snapshot");
    assert_eq!(frames[0]["conversation_id"], "");
    assert_eq!(frames[0]["request_id"], "bound-status");
    assert_eq!(frames[1]["status"], "preparing");
    assert_eq!(frames[1]["conversation_id"], "");
    assert_eq!(frames[1]["voice_loading"], true);
    assert_eq!(frames[2]["status"], "transcribing");
    assert_eq!(frames[3]["type"], "voice_transcription");
    assert_eq!(frames[3]["request_id"], "spoken");
    assert_eq!(frames[3]["text"], "scripted transcript");
    assert_eq!(
        frames[4],
        json!({
            "type": "error",
            "code": "ERROR",
            "message": "Session manager not available",
        })
    );
}

#[tokio::test]
async fn voice_status_and_model_preparation_work_before_any_chat_is_bound() {
    let recording = Arc::new(RecordingSocket::default());
    let connection = WsConnection {
        sender: recording.clone(),
        ..socket(1)
    };
    let chat = Arc::new(ChatRuntime::default());
    let models = Arc::new(ScriptedModels::default());
    let (_publisher, config) = watch::channel(ConfigEpoch::unpublished());
    let host = Arc::new(NativeVoiceWsHost::new(
        chat,
        None,
        models.clone(),
        BroadcastBroker::default(),
        config,
        64 * 1024,
    ));
    let voice = VoiceWs::new(host, Arc::new(AttachedSpeech::default()), None);

    voice
        .handle(
            &connection,
            "voice_status_request",
            json!({ "request_id": "initial-status", "want_stt": false }),
        )
        .await
        .expect("global status before a chat is bound");
    voice
        .handle(
            &connection,
            "voice_prepare",
            json!({ "conversation_id": "new-conversation", "stt_enabled": true }),
        )
        .await
        .expect("global warmup before a chat is bound");

    let restricted = WsConnection {
        caller: Caller::Agent(AgentClaims {
            kind: "session".into(),
            session_id: SESSION.into(),
            project_id: PROJECT.into(),
            machine_id: "fixture-machine".into(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 0,
            exp: 1,
        }),
        ..socket(2)
    };
    assert!(
        voice
            .handle(&restricted, "voice_status_request", json!({}))
            .await
            .is_err()
    );
    assert!(
        voice
            .handle(&restricted, "voice_prepare", json!({"stt_enabled": true}))
            .await
            .is_err()
    );

    let frames = recording.0.lock().expect("socket frame log");
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["status"], "snapshot");
    assert_eq!(frames[0]["request_id"], "initial-status");
    assert_eq!(frames[0]["conversation_id"], "");
    assert_eq!(frames[1]["status"], "preparing");
    assert_eq!(frames[1]["conversation_id"], "new-conversation");
    assert_eq!(
        *models.prepares.lock().expect("prepare log"),
        [(Some(true), None)]
    );
}
