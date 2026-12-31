//! VOICE registers its WebSocket ports from the supplied `FamilyContext` alone (#27006).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gobby_core::admission::{Caller, Confinement};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::websocket::{
    WsConnection, WsConnectionId, WsDisconnectReason, WsFamilyPorts, WsFrame, WsHandlerError,
    WsSendRefused, WsSender,
};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_core::voice::AttachedVoice;
use gobby_voice::VOICE;
use gobby_voice::VoiceFamily;
use gobby_voice::attached::AttachedSpeech;
use gobby_voice::stream::{FrameReceipt, Listener, ListenerOutcome, ListenerWire};
use gobby_voice::stt::{SttEngine, SttError, TranscribeRequest, Transcription};
use gobby_voice::ws::{VoiceDestination, VoiceTarget, VoiceWsHost, VoiceWsHostPort};
use serde_json::{Map, Value, json};

const VOICE_MESSAGES: [&str; 6] = [
    "tts_pin",
    "tts_stop",
    "voice_audio",
    "voice_mode_toggle",
    "voice_prepare",
    "voice_status_request",
];

struct RefusingPublisher;

impl FramePublisher for RefusingPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

/// A listener transport that accepts every pair.
struct NoWire;

impl ListenerWire for NoWire {
    fn send_audio(
        &mut self,
        _receipt: FrameReceipt,
        _frames: [WsFrame; 2],
    ) -> Result<(), WsSendRefused> {
        Ok(())
    }

    fn finish(&mut self, _listener: Listener, _reply_id: &str, _outcome: ListenerOutcome) {}
}

#[derive(Default)]
struct Socket(Mutex<Vec<Value>>);

impl WsSender for Socket {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        if let WsFrame::Text(body) = frame {
            self.0
                .lock()
                .unwrap()
                .push(serde_json::from_str(&body).unwrap_or(Value::Null));
        }
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

/// Answers connection 1 as the owner of conversation "conversation" and session "session".
#[derive(Default)]
struct Host {
    events: Mutex<Vec<&'static str>>,
}

impl Host {
    fn events(&self) -> Vec<&'static str> {
        self.events.lock().unwrap().clone()
    }
}

impl VoiceWsHost for Host {
    fn resolve<'a>(
        &'a self,
        connection: &'a WsConnection,
        conversation_id: Option<&'a str>,
    ) -> BoxFut<'a, Option<VoiceTarget>> {
        Box::pin(async move {
            self.events.lock().unwrap().push("resolve");
            (connection.id == WsConnectionId::new(1)
                && matches!(conversation_id, None | Some("conversation")))
            .then(|| VoiceTarget {
                project_id: "project".into(),
                conversation_id: "conversation".into(),
                session_id: "session".into(),
                attached_session_id: None,
            })
        })
    }

    fn status(&self, _want_stt: Option<bool>, _want_tts: Option<bool>) -> Map<String, Value> {
        self.events.lock().unwrap().push("status");
        Map::new()
    }

    fn prepare(&self, _want_stt: Option<bool>, _want_tts: Option<bool>) {
        self.events.lock().unwrap().push("prepare");
    }

    fn max_message_bytes(&self) -> usize {
        1024
    }

    fn submit_transcript<'a>(
        &'a self,
        _connection: &'a WsConnection,
        _target: &'a VoiceTarget,
        _destination: VoiceDestination<'a>,
        _request_id: &'a str,
        _text: &'a str,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            self.events.lock().unwrap().push("submit");
            Ok(())
        })
    }

    fn unload_if_idle(&self) {
        self.events.lock().unwrap().push("unload");
    }

    fn broadcast_to_conversation<'a>(
        &'a self,
        _target: &'a VoiceTarget,
        _frame: Value,
    ) -> BoxFut<'a, ()> {
        self.events.lock().unwrap().push("broadcast");
        Box::pin(async {})
    }
}

fn context(extensions: Extensions) -> Arc<FamilyContext> {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    Arc::new(FamilyContext::new(ContextParts {
        publisher: Arc::new(RefusingPublisher),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    }))
}

fn extensions(host: Option<&Arc<Host>>, speech: Option<&Arc<AttachedSpeech>>) -> Extensions {
    let mut extensions = Extensions::new();
    if let Some(host) = host {
        let host: Arc<dyn VoiceWsHost> = host.clone();
        extensions.insert(VoiceWsHostPort(host));
    }
    if let Some(speech) = speech {
        extensions.insert_shared(Arc::clone(speech));
    }
    extensions
}

fn ports(context: &Arc<FamilyContext>) -> WsFamilyPorts {
    <VoiceFamily as RouteFamily<Arc<FamilyContext>>>::websocket(&VOICE, context)
}

fn speech() -> Arc<AttachedSpeech> {
    Arc::new(AttachedSpeech::new(|_, _, _| None, NoWire))
}

fn connection(caller: Caller, socket: &Arc<Socket>) -> WsConnection {
    WsConnection {
        id: WsConnectionId::new(1),
        caller,
        sender: socket.clone(),
    }
}

fn browser() -> Caller {
    Caller::Browser {
        user_id: "user".into(),
    }
}

#[test]
fn voice_ports_register_when_both_extensions_present() {
    let host = Arc::new(Host::default());
    let speech = speech();
    let ports = ports(&context(extensions(Some(&host), Some(&speech))));
    let claims = ports.claims.as_ref().map(|port| {
        let mut types: Vec<&str> = port.claims().iter().map(|c| c.message_type).collect();
        types.sort_unstable();
        types
    });
    assert_eq!(claims, Some(VOICE_MESSAGES.to_vec()));
    assert!(
        ports.lifecycle.is_some(),
        "Voice registers its lifecycle port"
    );
    assert!(
        ports.conversation_ids.is_none(),
        "chat owns conversation ids"
    );
}

#[test]
fn voice_ports_absent_without_attached_speech() {
    let host = Arc::new(Host::default());
    let ports = ports(&context(extensions(Some(&host), None)));
    assert!(ports.claims.is_none());
    assert!(ports.lifecycle.is_none());
}

#[test]
fn voice_ports_absent_without_host() {
    let speech = speech();
    let ports = ports(&context(extensions(None, Some(&speech))));
    assert!(ports.claims.is_none());
    assert!(ports.lifecycle.is_none());
}

#[tokio::test]
async fn voice_ports_are_scoped_to_the_supplied_context() {
    let host_a = Arc::new(Host::default());
    let speech_a = speech();
    let context_a = context(extensions(Some(&host_a), Some(&speech_a)));
    let ports_a = ports(&context_a);
    assert!(ports_a.claims.is_some(), "A registers its ports");

    let bare = ports(&context(Extensions::new()));
    assert!(bare.claims.is_none(), "B without extensions gets no ports");
    assert!(
        bare.lifecycle.is_none(),
        "B without extensions gets no ports"
    );

    let host_b = Arc::new(Host::default());
    let speech_b = speech();
    speech_a
        .set_speech(WsConnectionId::new(1), "session", true)
        .await;
    speech_b
        .set_speech(WsConnectionId::new(1), "session", true)
        .await;
    let ports_b = ports(&context(extensions(Some(&host_b), Some(&speech_b))));
    let lifecycle = ports_b.lifecycle.as_ref();
    assert!(
        lifecycle.is_some(),
        "B with its own host and speech gets ports"
    );
    let socket = Arc::new(Socket::default());
    if let Some(lifecycle) = lifecycle {
        let detached = lifecycle
            .disconnected(
                &connection(browser(), &socket),
                WsDisconnectReason::SocketClose,
            )
            .await;
        assert!(detached.is_ok());
    }
    assert!(!speech_b.is_voice_mode("session"), "B's speech is released");
    assert!(speech_a.is_voice_mode("session"), "A's speech is untouched");
    assert!(host_a.events().is_empty(), "A's host sees nothing");
    assert_eq!(host_b.events(), ["unload"]);
}

#[tokio::test]
async fn voice_ws_shares_the_lane_attached_speech() {
    let host = Arc::new(Host::default());
    let speech = speech();
    let ports = ports(&context(extensions(Some(&host), Some(&speech))));
    speech
        .set_speech(WsConnectionId::new(1), "session", true)
        .await;
    let socket = Arc::new(Socket::default());
    let lifecycle = ports.lifecycle.as_ref();
    assert!(lifecycle.is_some(), "Voice registers its lifecycle port");
    if let Some(lifecycle) = lifecycle {
        let detached = lifecycle
            .disconnected(
                &connection(browser(), &socket),
                WsDisconnectReason::SocketClose,
            )
            .await;
        assert!(detached.is_ok());
    }
    assert!(
        !speech.is_voice_mode("session"),
        "the detach releases the inserted AttachedSpeech"
    );
}

#[derive(Default)]
struct RecordingStt(Mutex<Vec<(Vec<u8>, String)>>);

impl SttEngine for RecordingStt {
    fn is_available(&self) -> bool {
        true
    }

    fn transcribe<'a>(
        &'a self,
        request: TranscribeRequest<'a>,
    ) -> BoxFut<'a, Result<Transcription, SttError>> {
        Box::pin(async move {
            self.0
                .lock()
                .unwrap()
                .push((request.audio.to_vec(), request.mime_type.to_owned()));
            Ok(Transcription {
                text: "Fixture transcript.".into(),
                segments: Vec::new(),
                language: None,
                task: request.task,
            })
        })
    }
}

#[tokio::test]
async fn registered_voice_audio_uses_the_context_engine() {
    let host = Arc::new(Host::default());
    let speech = speech();
    let engine = Arc::new(RecordingStt::default());
    let mut services = extensions(Some(&host), Some(&speech));
    services.insert(engine.clone() as Arc<dyn SttEngine>);
    let context = context(services);
    let voice = ports(&context);
    let socket = Arc::new(Socket::default());
    let claims = voice.claims.expect("Voice registers its claim port");
    let frame = json!({
        "conversation_id": "conversation",
        "audio_data": "YQ==",
        "mime_type": "audio/ogg",
        "request_id": "fixture-request"
    });
    claims
        .handle(
            &connection(browser(), &socket),
            "voice_audio",
            frame.clone(),
        )
        .await
        .unwrap();
    assert!(engine.0.lock().unwrap().is_empty());
    assert_eq!(socket.0.lock().unwrap().remove(0)["status"], "error");

    context
        .config_publisher()
        .reload(|| async {
            Ok::<_, std::convert::Infallible>(ConfigEpoch {
                revision: 1,
                active_values: Arc::new(Map::from_iter([
                    ("voice.enabled".into(), Value::Bool(true)),
                    ("voice.stt_enabled".into(), Value::Bool(true)),
                ])),
            })
        })
        .await
        .unwrap();
    claims
        .handle(&connection(browser(), &socket), "voice_audio", frame)
        .await
        .unwrap();

    assert_eq!(
        *engine.0.lock().unwrap(),
        [(b"a".to_vec(), "audio/ogg".to_owned())]
    );
    let sent = socket.0.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["status"], "transcribing");
    assert_eq!(sent[1]["type"], "voice_transcription");
    assert_eq!(sent[1]["text"], "Fixture transcript.");
    assert_eq!(sent[1]["request_id"], "fixture-request");
    assert_eq!(host.events().last(), Some(&"submit"));
}

#[tokio::test]
async fn native_voice_audio_reports_sanitized_unavailability() {
    struct UnavailableStt(Option<&'static str>);

    impl SttEngine for UnavailableStt {
        fn is_available(&self) -> bool {
            false
        }

        fn transcribe<'a>(
            &'a self,
            _request: TranscribeRequest<'a>,
        ) -> BoxFut<'a, Result<Transcription, SttError>> {
            Box::pin(async { Err(SttError::Unavailable) })
        }

        fn cache_permissions_reason(&self) -> Option<&'static str> {
            self.0
        }
    }

    let permission_reason =
        "Whisper cache folder permissions are unsafe. Restrict access to the daemon user.";
    for (diagnostic, expected) in [
        (
            None,
            "Native speech-to-text is unavailable. Check ffmpeg and Whisper model availability.",
        ),
        (Some(permission_reason), permission_reason),
    ] {
        let host = Arc::new(Host::default());
        let mut services = extensions(Some(&host), Some(&speech()));
        services.insert(Arc::new(UnavailableStt(diagnostic)) as Arc<dyn SttEngine>);
        let context = context(services);
        context
            .config_publisher()
            .reload(|| async {
                Ok::<_, std::convert::Infallible>(ConfigEpoch {
                    revision: 1,
                    active_values: Arc::new(Map::from_iter([
                        ("voice.enabled".into(), Value::Bool(true)),
                        ("voice.stt_enabled".into(), Value::Bool(true)),
                    ])),
                })
            })
            .await
            .unwrap();
        let socket = Arc::new(Socket::default());
        ports(&context)
            .claims
            .expect("Voice registers its claim port")
            .handle(
                &connection(browser(), &socket),
                "voice_audio",
                json!({"conversation_id": "conversation", "audio_data": "YQ=="}),
            )
            .await
            .unwrap();

        let frames = socket.0.lock().unwrap();
        let reply = frames.last().expect("native unavailable status");
        assert_eq!(reply["status"], "error");
        assert_eq!(reply["error"], expected);
    }
}

#[tokio::test]
async fn confined_browser_refused_through_registered_ports() {
    let host = Arc::new(Host::default());
    let speech = speech();
    let ports = ports(&context(extensions(Some(&host), Some(&speech))));
    let claims = ports.claims.as_ref();
    assert!(claims.is_some(), "Voice registers its claim port");
    let Some(claims) = claims else { return };
    let frame = json!({"conversation_id": "conversation", "enabled": true});

    let confined_socket = Arc::new(Socket::default());
    let confined = connection(
        Caller::BrowserConfined(Confinement {
            user_id: "user".into(),
            project_id: "one".into(),
            session_id: Some("session".into()),
            run_id: None,
            expires_at: i64::MAX,
        }),
        &confined_socket,
    );
    let refused = claims
        .handle(&confined, "voice_mode_toggle", frame.clone())
        .await;
    assert!(refused.is_err(), "a confined browser is refused");
    assert!(host.events().is_empty(), "a refused frame reaches no host");
    assert!(confined_socket.0.lock().unwrap().is_empty());
    assert!(!speech.is_voice_mode("session"));

    let socket = Arc::new(Socket::default());
    let admitted = claims
        .handle(&connection(browser(), &socket), "voice_mode_toggle", frame)
        .await;
    assert!(admitted.is_ok(), "an authorized browser is handled");
    assert_eq!(host.events().first(), Some(&"resolve"));
    let sent = socket.0.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["type"], "voice_status");
    assert_eq!(sent[0]["status"], "voice_mode_on");
    assert!(speech.is_voice_mode("session"));
}

#[test]
fn voice_family_default_backend_stays_proxy() {
    assert_eq!(
        <VoiceFamily as RouteFamily<Arc<FamilyContext>>>::default_backend(&VOICE),
        RouteBackend::Proxy
    );
}
