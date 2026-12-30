use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsDisconnectReason, WsFrame, WsHandlerError,
    WsLifecyclePort, WsSchedule, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use gobby_core::voice::AttachedVoice;
use gobby_voice::VoiceService;
use gobby_voice::attached::{AttachedSpeech, ReplySpeech};
use gobby_voice::stream::{FrameReceipt, Listener, ListenerOutcome, ListenerWire};
use gobby_voice::stt::{SttEngine, SttError, TranscribeRequest, Transcription};
use gobby_voice::ws::{VoiceAudioTarget, VoiceDestination, VoiceTarget, VoiceWs, VoiceWsHost};
use serde_json::{Map, Value, json};

#[path = "ws/recorded.rs"]
mod recorded;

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
        let WsFrame::Text(body) = frame else {
            panic!("expected a text frame")
        };
        self.0
            .lock()
            .unwrap()
            .push(serde_json::from_str(&body).unwrap());
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        panic!("Voice must leave the verified connection open")
    }
}

struct Host {
    defer_speech: bool,
    deferred_preferences: Mutex<Vec<bool>>,
    events: Mutex<Vec<&'static str>>,
    submissions: Mutex<Vec<(String, String, String)>>,
    broadcasts: Mutex<Vec<(String, Value)>>,
    timeout: Duration,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            defer_speech: false,
            deferred_preferences: Mutex::default(),
            events: Mutex::default(),
            submissions: Mutex::default(),
            broadcasts: Mutex::default(),
            timeout: Duration::from_secs(1),
        }
    }
}

impl VoiceWsHost for Host {
    fn resolve_audio<'a>(
        &'a self,
        connection: &'a WsConnection,
        conversation_id: Option<&'a str>,
    ) -> BoxFut<'a, Option<VoiceAudioTarget>> {
        Box::pin(async move {
            self.resolve(connection, conversation_id)
                .await
                .map(|target| VoiceAudioTarget::with_owner(target, (), self.defer_speech))
        })
    }

    fn submit_audio<'a>(
        &'a self,
        connection: &'a WsConnection,
        admission: &'a VoiceAudioTarget,
        destination: VoiceDestination<'a>,
        request_id: &'a str,
        text: &'a str,
        enable_speech: bool,
    ) -> BoxFut<'a, Result<bool, WsHandlerError>> {
        Box::pin(async move {
            if self.defer_speech {
                self.deferred_preferences
                    .lock()
                    .unwrap()
                    .push(enable_speech);
                if request_id == "refused" {
                    return Ok(false);
                }
            }
            self.submit_transcript(
                connection,
                admission.target(),
                destination,
                request_id,
                text,
            )
            .await
            .map(|()| true)
        })
    }

    fn resolve<'a>(
        &'a self,
        connection: &'a WsConnection,
        conversation_id: Option<&'a str>,
    ) -> BoxFut<'a, Option<VoiceTarget>> {
        Box::pin(async move {
            self.events.lock().unwrap().push("resolve");
            (matches!(connection.id.get(), 1 | 2)
                && matches!(conversation_id, None | Some("conversation" | "attached")))
            .then(|| VoiceTarget {
                conversation_id: conversation_id.unwrap_or("conversation").into(),
                project_id: "project".into(),
                session_id: "session".into(),
                attached_session_id: Some("attached".into()),
            })
        })
    }

    fn status(&self, want_stt: Option<bool>, want_tts: Option<bool>) -> Map<String, Value> {
        self.events.lock().unwrap().push("status");
        json!({"want_stt": want_stt, "want_tts": want_tts})
            .as_object()
            .unwrap()
            .clone()
    }

    fn prepare(&self, _want_stt: Option<bool>, _want_tts: Option<bool>) {
        self.events.lock().unwrap().push("prepare");
    }

    fn max_message_bytes(&self) -> usize {
        32
    }

    fn transcription_timeout(&self) -> Duration {
        self.timeout
    }

    fn submit_transcript<'a>(
        &'a self,
        connection: &'a WsConnection,
        target: &'a VoiceTarget,
        destination: VoiceDestination<'a>,
        request_id: &'a str,
        text: &'a str,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            self.events.lock().unwrap().push("submit");
            let session = match destination {
                VoiceDestination::Conversation { .. } => target.session_id.as_str(),
                VoiceDestination::AttachedSession {
                    session_id: "attached",
                } => "resolved-cli",
                VoiceDestination::AttachedSession { session_id } => {
                    let (code, message) = if session_id == "nonterminal" {
                        (
                            "UNSUPPORTED_SESSION_TYPE",
                            "send_to_cli_session only supports terminal sessions".to_owned(),
                        )
                    } else {
                        ("NOT_FOUND", format!("Session not found: {session_id}"))
                    };
                    let frame = json!({"type": "error", "message": message, "code": code});
                    return connection
                        .sender
                        .send(WsFrame::Text(frame.to_string()))
                        .await
                        .map_err(|_| WsHandlerError);
                }
            };
            self.submissions
                .lock()
                .unwrap()
                .push((session.into(), request_id.into(), text.into()));
            Ok(())
        })
    }

    fn unload_if_idle(&self) {
        self.events.lock().unwrap().push("unload");
    }

    fn broadcast_to_conversation<'a>(
        &'a self,
        target: &'a VoiceTarget,
        frame: Value,
    ) -> BoxFut<'a, ()> {
        self.events.lock().unwrap().push("broadcast");
        self.broadcasts
            .lock()
            .unwrap()
            .push((target.conversation_id.clone(), frame));
        Box::pin(async {})
    }
}

fn connection(caller: Caller, sender: Arc<Socket>) -> WsConnection {
    WsConnection {
        id: WsConnectionId::new(1),
        caller,
        sender,
    }
}

fn browser(id: u64, sender: Arc<Socket>) -> WsConnection {
    WsConnection {
        id: WsConnectionId::new(id),
        caller: Caller::Browser {
            user_id: "user".into(),
        },
        sender,
    }
}

fn fixture() -> (VoiceWs, Arc<AttachedSpeech>, Arc<Host>, Arc<Socket>) {
    let attached = Arc::new(AttachedSpeech::new(|_, _, _| None, NoWire));
    let host = Arc::new(Host::default());
    let socket = Arc::new(Socket::default());
    (
        VoiceWs::new(host.clone(), attached.clone(), None),
        attached,
        host,
        socket,
    )
}

#[tokio::test]
async fn six_voice_claims_replay_python() {
    let (voice, _, host, socket) = fixture();
    let connection = connection(
        Caller::Browser {
            user_id: "user".into(),
        },
        socket.clone(),
    );
    let claims = voice.claims();
    assert_eq!(claims.len(), 6);
    for (kind, data) in [
        (
            "voice_status_request",
            json!({"request_id": "one", "want_stt": "invalid", "want_tts": false}),
        ),
        (
            "voice_prepare",
            json!({"stt_enabled": false, "tts_enabled": true}),
        ),
        ("voice_mode_toggle", json!({"enabled": false})),
        ("tts_stop", json!({})),
        ("tts_pin", json!({"pinned": true})),
        (
            "voice_audio",
            json!({"request_id": "two", "target_session_id": "attached"}),
        ),
    ] {
        let claim = claims
            .iter()
            .find(|claim| claim.message_type == kind)
            .unwrap();
        assert!(matches!((claim.schedule)(&Value::Null), WsSchedule::OnLoop));
        let mut frame = data;
        frame["conversation_id"] = json!("conversation");
        voice
            .handle(&connection, claim.message_type, frame)
            .await
            .unwrap();
    }
    assert_eq!(
        *socket.0.lock().unwrap(),
        [
            json!({"type":"voice_status", "conversation_id":"conversation", "status":"snapshot", "request_id":"one", "want_stt":null, "want_tts":false}),
            json!({"type":"voice_status", "conversation_id":"conversation", "status":"preparing", "want_stt":false, "want_tts":true}),
            // Speech off is this connection's alone, so only it hears idle (named difference).
            json!({"type":"tts_status", "conversation_id":"conversation", "status":"idle"}),
            json!({"type":"voice_status", "conversation_id":"conversation", "status":"voice_mode_off", "want_stt":false, "want_tts":false}),
            json!({"type":"voice_status", "conversation_id":"conversation", "status":"error", "request_id":"two", "error":"No audio data provided"}),
        ]
    );
    assert_eq!(
        *host.events.lock().unwrap(),
        [
            "status",
            "resolve",
            "prepare",
            "status",
            "resolve",
            "status",
            "resolve",
            "broadcast",
            "resolve",
            "resolve",
            "broadcast",
        ]
    );
    // Python cancels the session's speech and tells the whole conversation it is idle first.
    let idle = json!({"type": "tts_status", "conversation_id": "conversation", "status": "idle"});
    assert_eq!(
        *host.broadcasts.lock().unwrap(),
        [
            ("conversation".to_owned(), idle.clone()),
            ("conversation".to_owned(), idle),
        ]
    );
}

#[tokio::test]
async fn speech_on_off_and_pin_belong_to_each_connection() {
    let (voice, attached, host, first_socket) = fixture();
    let second_socket = Arc::new(Socket::default());
    let first = browser(1, first_socket.clone());
    let second = browser(2, second_socket.clone());
    let frame = |enabled: bool| json!({"conversation_id": "conversation", "enabled": enabled});
    assert!(!attached.is_voice_mode("session"), "speech starts off");

    voice
        .handle(&first, "voice_mode_toggle", frame(true))
        .await
        .unwrap();
    assert!(attached.is_voice_mode("session"));
    voice
        .handle(
            &second,
            "voice_prepare",
            json!({"conversation_id": "conversation", "tts_enabled": true}),
        )
        .await
        .unwrap();
    voice
        .handle(&first, "voice_mode_toggle", frame(false))
        .await
        .unwrap();
    assert!(
        attached.is_voice_mode("session"),
        "the second still listens"
    );
    let idle = json!({"type": "tts_status", "conversation_id": "conversation", "status": "idle"});
    assert!(first_socket.0.lock().unwrap().contains(&idle));
    assert!(!second_socket.0.lock().unwrap().contains(&idle));
    assert!(host.broadcasts.lock().unwrap().is_empty());

    voice
        .handle(
            &second,
            "tts_pin",
            json!({"conversation_id": "conversation", "pinned": true}),
        )
        .await
        .unwrap();
    attached.focus(second.id, Some("elsewhere"));
    assert!(
        attached.is_voice_mode("session"),
        "the pin holds the session"
    );
    assert!(!attached.is_voice_mode("elsewhere"));
    voice
        .handle(
            &second,
            "tts_pin",
            json!({"conversation_id": "conversation", "pinned": false}),
        )
        .await
        .unwrap();
    attached.focus(second.id, Some("elsewhere"));
    assert!(attached.is_voice_mode("elsewhere"));
    assert!(!attached.is_voice_mode("session"));
}

#[tokio::test]
async fn confined_voice_frames_never_reach_handler() {
    let (voice, attached, host, socket) = fixture();
    let connection = connection(
        Caller::BrowserConfined(Confinement {
            user_id: "user".into(),
            project_id: "one".into(),
            session_id: Some("session".into()),
            run_id: None,
            expires_at: i64::MAX,
        }),
        socket.clone(),
    );
    let claims = voice.claims();
    assert_eq!(claims.len(), 6);
    for claim in claims {
        let frame = json!({"conversation_id":"conversation", "enabled":true, "audio_data":"YQ=="});
        assert!(
            voice
                .handle(&connection, claim.message_type, frame)
                .await
                .is_err()
        );
    }
    assert!(host.events.lock().unwrap().is_empty());
    assert!(socket.0.lock().unwrap().is_empty());
    assert!(!attached.is_voice_mode("session"));
}

#[tokio::test]
async fn requested_conversation_requires_owner_admission() {
    let (voice, attached, host, socket) = fixture();
    let connection = connection(
        Caller::Browser {
            user_id: "user".into(),
        },
        socket.clone(),
    );
    let frame = json!({"conversation_id":"foreign", "enabled":true});
    assert!(
        voice
            .handle(&connection, "voice_mode_toggle", frame)
            .await
            .is_err()
    );
    assert!(!attached.is_voice_mode("foreign"));
    assert!(!attached.is_voice_mode("session"));
    assert_eq!(*host.events.lock().unwrap(), ["resolve"]);
    assert!(socket.0.lock().unwrap().is_empty());
}

#[derive(Default)]
struct Transcriber {
    calls: Mutex<Vec<(Vec<u8>, String)>>,
    pending: bool,
    error: Option<SttError>,
}

impl SttEngine for Transcriber {
    fn is_available(&self) -> bool {
        true
    }

    fn transcribe<'a>(
        &'a self,
        request: TranscribeRequest<'a>,
    ) -> BoxFut<'a, Result<Transcription, SttError>> {
        self.calls
            .lock()
            .unwrap()
            .push((request.audio.to_vec(), request.mime_type.into()));
        Box::pin(async move {
            if self.pending {
                std::future::pending().await
            } else if let Some(error) = self.error {
                Err(error)
            } else {
                Ok(Transcription {
                    text: "heard".into(),
                    segments: Vec::new(),
                    language: None,
                    task: request.task,
                })
            }
        })
    }
}

#[tokio::test]
async fn prebind_speech_preference_follows_the_first_authorized_audio_target() {
    let host = Arc::new(Host::default());
    let transcriber = Arc::new(Transcriber::default());
    let attached = Arc::new(AttachedSpeech::new(|_, _, _| None, NoWire));
    let voice = VoiceWs::new(
        host,
        attached.clone(),
        Some(VoiceService::new(Some(transcriber), None)),
    );
    let socket = Arc::new(Socket::default());
    let connection = browser(1, socket);
    voice
        .handle(
            &connection,
            "voice_prepare",
            json!({ "conversation_id": "foreign", "stt_enabled": false, "tts_enabled": true }),
        )
        .await
        .expect("global warmup");
    assert!(!attached.is_voice_mode("foreign"));
    assert!(!attached.is_voice_mode("session"));
    voice
        .handle(
            &connection,
            "voice_audio",
            json!({ "conversation_id": "conversation", "audio_data": "YQ==", "request_id": "first" }),
        )
        .await
        .expect("authorized audio");
    assert!(attached.is_voice_mode("session"));
}

#[tokio::test]
async fn a_refused_first_transcript_keeps_speech_preference_for_the_accepted_retry() {
    let host = Arc::new(Host {
        defer_speech: true,
        ..Host::default()
    });
    let attached = Arc::new(AttachedSpeech::new(|_, _, _| None, NoWire));
    let voice = VoiceWs::new(
        host.clone(),
        attached.clone(),
        Some(VoiceService::new(
            Some(Arc::new(Transcriber::default())),
            None,
        )),
    );
    let connection = browser(1, Arc::new(Socket::default()));
    voice
        .handle(
            &connection,
            "voice_prepare",
            json!({
                "conversation_id": "foreign", "stt_enabled": false, "tts_enabled": true,
            }),
        )
        .await
        .expect("pending speech");
    for request_id in ["refused", "accepted", "later"] {
        voice.handle(&connection, "voice_audio", json!({
            "conversation_id": "conversation", "audio_data": "YQ==", "request_id": request_id,
        })).await.expect("audio handled");
        assert!(!attached.is_voice_mode("session"));
    }
    assert_eq!(
        *host.deferred_preferences.lock().unwrap(),
        [true, true, false]
    );
}

#[tokio::test]
async fn attached_target_follows_admitted_chat_ingress() {
    let host = Arc::new(Host::default());
    let transcriber = Arc::new(Transcriber::default());
    let attached = Arc::new(AttachedSpeech::new(|_, _, _| None, NoWire));
    let voice = VoiceWs::new(
        host.clone(),
        attached,
        Some(VoiceService::new(Some(transcriber.clone()), None)),
    );
    let socket = Arc::new(Socket::default());
    let connection = connection(
        Caller::Browser {
            user_id: "user".into(),
        },
        socket.clone(),
    );
    let mut frame = json!({
        "conversation_id": "conversation", "project_id": "project", "audio_data": "Y !Q==extra",
        "target_session_id": "foreign", "request_id": "voice-request"
    });
    for (selector, code, message) in [
        ("foreign", "NOT_FOUND", "Session not found: foreign"),
        (
            "nonterminal",
            "UNSUPPORTED_SESSION_TYPE",
            "send_to_cli_session only supports terminal sessions",
        ),
    ] {
        frame["target_session_id"] = json!(selector);
        voice
            .handle(&connection, "voice_audio", frame.clone())
            .await
            .unwrap();
        let responses = std::mem::take(&mut *socket.0.lock().unwrap());
        assert_eq!(responses.len(), 3);
        assert_eq!(responses[0]["status"], "transcribing");
        assert_eq!(responses[1]["type"], "voice_transcription");
        assert_eq!(responses[1]["text"], "heard");
        assert_eq!(
            responses[2],
            json!({"type": "error", "message": message, "code": code})
        );
    }
    assert!(host.submissions.lock().unwrap().is_empty());
    for (conversation, explicit) in [
        ("conversation", Some(" attached ")),
        ("attached", None),
        ("conversation", None),
    ] {
        frame["conversation_id"] = json!(conversation);
        frame["target_session_id"] = json!(explicit);
        voice
            .handle(&connection, "voice_audio", frame.clone())
            .await
            .unwrap();
        let responses = std::mem::take(&mut *socket.0.lock().unwrap());
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["status"], "transcribing");
        assert_eq!(responses[1]["type"], "voice_transcription");
    }
    assert_eq!(
        transcriber.calls.lock().unwrap().as_slice(),
        vec![(b"a".to_vec(), "audio/webm".to_owned()); 5]
    );
    assert_eq!(
        host.submissions.lock().unwrap().as_slice(),
        ["resolved-cli", "resolved-cli", "session"].map(|session| (
            session.to_owned(),
            "voice-request".to_owned(),
            "heard".to_owned()
        ))
    );
}

#[tokio::test]
async fn audio_respects_transport_bound_and_deadline() {
    let host = Arc::new(Host {
        timeout: Duration::from_millis(50),
        ..Host::default()
    });
    let transcriber = Arc::new(Transcriber {
        pending: true,
        ..Transcriber::default()
    });
    let voice = VoiceWs::new(
        host.clone(),
        Arc::new(AttachedSpeech::default()),
        Some(VoiceService::new(Some(transcriber.clone()), None)),
    );
    let socket = Arc::new(Socket::default());
    let connection = connection(
        Caller::Browser {
            user_id: "user".into(),
        },
        socket.clone(),
    );
    let oversized = json!({"conversation_id": "conversation", "audio_data": "AAAA".repeat(9)});
    voice
        .handle(&connection, "voice_audio", oversized)
        .await
        .unwrap();
    assert!(transcriber.calls.lock().unwrap().is_empty());
    let admitted = json!({"conversation_id": "conversation", "audio_data": "YQ=="});
    voice
        .handle(&connection, "voice_audio", admitted)
        .await
        .unwrap();
    assert_eq!(transcriber.calls.lock().unwrap().len(), 1);
    assert!(host.submissions.lock().unwrap().is_empty());
    let frames = socket.0.lock().unwrap();
    assert_eq!(frames.len(), 4);
    assert_eq!(frames[1]["error"], "The recording is invalid or too large.");
    assert_eq!(frames[3]["error"], "Speech-to-text timed out");
}

async fn websocket_transcription_error(error: SttError) -> Value {
    let transcriber = Arc::new(Transcriber {
        error: Some(error),
        ..Transcriber::default()
    });
    let voice = VoiceWs::new(
        Arc::new(Host::default()),
        Arc::new(AttachedSpeech::default()),
        Some(VoiceService::new(Some(transcriber.clone()), None)),
    );
    let socket = Arc::new(Socket::default());
    let connection = browser(1, socket.clone());
    voice
        .handle(
            &connection,
            "voice_audio",
            json!({"conversation_id": "conversation", "audio_data": "YQ=="}),
        )
        .await
        .unwrap();
    assert_eq!(transcriber.calls.lock().unwrap().len(), 1);
    let frames = socket.0.lock().unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["status"], "transcribing");
    frames[1]["error"].clone()
}

#[tokio::test]
async fn undecodable_audio_keeps_the_generic_websocket_error() {
    assert_eq!(
        websocket_transcription_error(SttError::InvalidAudio).await,
        "Speech-to-text failed"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn tiny_audio_uses_the_python_recording_guidance() {
    let directory = tempfile::tempdir().unwrap();
    let engine = gobby_voice::stt::whisper_engine(directory.path(), &[]).unwrap();
    let error = engine
        .transcribe(TranscribeRequest {
            audio: b"a",
            mime_type: "audio/webm",
            task: gobby_voice::stt::TranscriptionTask::Transcribe,
            language: None,
            prompt: None,
            deadline: std::time::Instant::now() + Duration::from_secs(30),
        })
        .await
        .unwrap_err();
    assert_eq!(
        websocket_transcription_error(error).await,
        "Recording too short — try speaking a bit longer."
    );
}

#[tokio::test]
async fn voice_idle_checks_run_after_owner_events() {
    let (voice, attached, host, socket) = fixture();
    let first = browser(1, socket.clone());
    let second = browser(2, socket);
    let on = json!({"conversation_id": "conversation", "enabled": true});
    voice
        .handle(&first, "voice_mode_toggle", on.clone())
        .await
        .unwrap();
    voice
        .handle(&second, "voice_mode_toggle", on)
        .await
        .unwrap();
    attached.focus(second.id, Some("another"));
    host.events.lock().unwrap().clear();
    voice
        .disconnected(&first, WsDisconnectReason::SocketClose)
        .await
        .unwrap();
    assert!(!attached.is_voice_mode("session"), "only its listener left");
    assert!(attached.is_voice_mode("another"));
    assert_eq!(*host.events.lock().unwrap(), ["unload"]);
    voice.drain();
    assert_eq!(*host.events.lock().unwrap(), ["unload", "unload"]);
}

/// Speech whose flush never completes, so its reply stays in flight.
struct HeldFlush {
    flushing: Arc<AtomicBool>,
    retired: Arc<AtomicBool>,
}

impl ReplySpeech for HeldFlush {
    fn feed(&mut self, _text: &str) -> Result<(), gobby_core::voice::VoiceError> {
        Ok(())
    }

    fn flush(&mut self) -> BoxFut<'_, Result<(), gobby_core::voice::VoiceError>> {
        Box::pin(async {
            self.flushing.store(true, Ordering::SeqCst);
            std::future::pending().await
        })
    }
}

impl Drop for HeldFlush {
    fn drop(&mut self) {
        self.retired.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn released_session_speech_is_retired_before_release_returns() {
    // An owner clear, delete or detach must not leave a reply speaking.
    let flushing = Arc::new(AtomicBool::new(false));
    let retired = Arc::new(AtomicBool::new(false));
    let attached = Arc::new(AttachedSpeech::new(
        {
            let flushing = Arc::clone(&flushing);
            let retired = Arc::clone(&retired);
            move |_, _, _| {
                Some(Box::new(HeldFlush {
                    flushing: Arc::clone(&flushing),
                    retired: Arc::clone(&retired),
                }))
            }
        },
        NoWire,
    ));
    let ws = VoiceWs::new(Arc::new(Host::default()), attached.clone(), None);
    ws.handle(
        &browser(1, Arc::new(Socket::default())),
        "voice_mode_toggle",
        json!({"conversation_id": "conversation", "enabled": true}),
    )
    .await
    .unwrap();
    let speaking = tokio::spawn({
        let attached = Arc::clone(&attached);
        async move {
            attached
                .speak_final_reply("session", "reply", "Spoken.")
                .await
        }
    });
    let started = tokio::time::timeout(Duration::from_secs(8), async {
        while !flushing.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(started.is_ok(), "the final reply must start speaking");
    ws.release_session("session").await;
    assert!(
        retired.load(Ordering::SeqCst),
        "release returned while speaking"
    );
    assert!(speaking.await.unwrap().is_ok());
}
