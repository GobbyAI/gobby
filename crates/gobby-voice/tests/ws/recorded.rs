use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsHandlerError, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use gobby_core::voice::AttachedVoice;
use gobby_voice::VoiceService;
use gobby_voice::attached::AttachedSpeech;
use gobby_voice::stt::{SttEngine, SttError, TranscribeRequest, Transcription};
use gobby_voice::ws::{VoiceDestination, VoiceTarget, VoiceWs, VoiceWsHost};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use super::NoWire;

const CORPUS: &str = include_str!("../../../../tests/contracts/voice/cases.json");

struct Replay {
    id: String,
    snapshot: Map<String, Value>,
    trace: Mutex<Vec<Value>>,
}

impl Replay {
    fn push(&self, frame: Value) {
        self.trace.lock().unwrap().push(frame);
    }

    fn frame(&self, payload: Value) {
        let kind = payload["type"].as_str().unwrap();
        let phase = match payload["status"].as_str() {
            Some(status) => format!("{kind}:{status}"),
            None => kind.into(),
        };
        self.push(json!({"phase": phase, "payload": payload}));
    }
}

impl WsSender for Replay {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async move {
            let WsFrame::Text(text) = frame else {
                panic!("unexpected binary frame in {}", self.id);
            };
            self.frame(serde_json::from_str(&text).unwrap());
            Ok(())
        })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        panic!("unexpected close in {}", self.id);
    }
}

impl VoiceWsHost for Replay {
    fn resolve<'a>(
        &'a self,
        _connection: &'a WsConnection,
        conversation_id: Option<&'a str>,
    ) -> BoxFut<'a, Option<VoiceTarget>> {
        Box::pin(async move {
            Some(VoiceTarget {
                project_id: "project".into(),
                conversation_id: conversation_id?.into(),
                session_id: "voice-fixture-session".into(),
                attached_session_id: (self.id == "audio_attached")
                    .then(|| "voice-fixture-session".into()),
            })
        })
    }

    fn status(&self, want_stt: Option<bool>, want_tts: Option<bool>) -> Map<String, Value> {
        let expected = match self.id.as_str() {
            "audio_no_stt" => (Some(true), Some(false)),
            "toggle_on" => (Some(false), Some(true)),
            "toggle_off" => (Some(false), Some(false)),
            "prepare" => (Some(true), Some(true)),
            _ => (Some(true), Some(false)),
        };
        assert_eq!((want_stt, want_tts), expected, "{}", self.id);
        self.snapshot.clone()
    }

    fn prepare(&self, want_stt: Option<bool>, want_tts: Option<bool>) {
        self.push(json!({
            "phase": "warmup",
            "payload": {"want_stt": want_stt, "want_tts": want_tts, "started": true},
        }));
    }

    fn max_message_bytes(&self) -> usize {
        4096
    }

    fn transcription_timeout(&self) -> Duration {
        Duration::from_millis(200)
    }

    fn submit_transcript<'a>(
        &'a self,
        _connection: &'a WsConnection,
        target: &'a VoiceTarget,
        destination: VoiceDestination<'a>,
        request_id: &'a str,
        text: &'a str,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        Box::pin(async move {
            let (phase, payload) = match destination {
                VoiceDestination::Conversation { project_id } => (
                    "chat_message",
                    json!({"type": "chat_message", "content": text,
                        "conversation_id": target.conversation_id, "request_id": request_id,
                        "project_id": project_id}),
                ),
                VoiceDestination::AttachedSession { session_id } => (
                    "send_to_cli_session",
                    json!({"session_id": session_id, "content": text, "client_message_id": request_id}),
                ),
            };
            self.push(json!({"phase": phase, "payload": payload}));
            Ok(())
        })
    }

    fn unload_if_idle(&self) {}

    fn broadcast_to_conversation<'a>(
        &'a self,
        _target: &'a VoiceTarget,
        frame: Value,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.frame(frame);
        })
    }
}

impl SttEngine for Replay {
    fn is_available(&self) -> bool {
        true
    }

    fn transcribe<'a>(
        &'a self,
        request: TranscribeRequest<'a>,
    ) -> BoxFut<'a, Result<Transcription, SttError>> {
        Box::pin(async move {
            self.push(json!({"phase": "stt", "mime_type": request.mime_type,
                "base64": STANDARD.encode(request.audio), "size": request.audio.len(),
                "sha256": format!("{:x}", Sha256::digest(request.audio))}));
            let text = match self.id.as_str() {
                "audio_timeout" => return std::future::pending().await,
                "audio_tiny" => return Err(SttError::TooShort),
                "audio_generic_failure" => return Err(SttError::Failed),
                "audio_empty" => "",
                "audio_chat" | "audio_attached" => "Synthetic transcription.",
                _ => panic!("unexpected STT call in {}", self.id),
            };
            Ok(Transcription {
                text: text.into(),
                segments: Vec::new(),
                language: None,
                task: request.task,
            })
        })
    }
}

fn snapshot_at_host_boundary(trace: &[Value]) -> Map<String, Value> {
    let mut values = trace
        .iter()
        .find_map(|entry| match entry["phase"].as_str() {
            Some(
                "voice_status:snapshot"
                | "voice_status:preparing"
                | "voice_status:voice_mode_on"
                | "voice_status:voice_mode_off",
            ) => entry["payload"].as_object().cloned(),
            _ => None,
        })
        .unwrap_or_default();
    for key in ["type", "conversation_id", "status", "request_id"] {
        values.remove(key);
    }
    values
}

fn assert_trace(id: &str, mut actual: Vec<Value>, mut recorded: Vec<Value>) {
    for entry in &mut recorded {
        if entry["phase"] == "voice_status:error" && id == "audio_malformed" {
            // Native rejects malformed and oversized inputs with one path-free message.
            entry["payload"]["error"] = json!("The recording is invalid or too large.");
        }
    }
    for entry in &mut actual {
        if entry["phase"] == "voice_transcription" {
            // Python's fixture recorded 125 ms from a fake clock. Native reports its elapsed time.
            assert!(entry["payload"]["duration_ms"].is_u64(), "{id}");
            entry["payload"]
                .as_object_mut()
                .unwrap()
                .remove("duration_ms");
        }
    }
    for entry in &mut recorded {
        if entry["phase"] == "voice_transcription" {
            entry["payload"]
                .as_object_mut()
                .unwrap()
                .remove("duration_ms");
        }
    }
    assert_eq!(actual, recorded, "{id}");
}

#[tokio::test(start_paused = true)]
async fn recorded_websocket_cases() {
    let corpus: Value = serde_json::from_str(CORPUS).unwrap();
    assert_eq!(corpus["schema_version"], 1);
    let cases = corpus["cases"].as_array().unwrap();
    let mut ids = std::collections::HashSet::new();
    for case in cases {
        assert!(
            ids.insert(case["id"].as_str().unwrap()),
            "duplicate corpus ID"
        );
        assert!(matches!(case["kind"].as_str(), Some("ws" | "tts" | "http")));
    }
    for case in cases.iter().filter(|case| case["kind"] == "ws") {
        let id = case["id"].as_str().unwrap();
        let trace = case["trace"].as_array().unwrap();
        let replay = Arc::new(Replay {
            id: id.into(),
            snapshot: snapshot_at_host_boundary(trace),
            trace: Mutex::new(Vec::new()),
        });
        let attached = Arc::new(AttachedSpeech::new(|_, _, _| None, NoWire));
        let service = (id != "audio_no_stt").then(|| {
            let stt: Arc<dyn SttEngine> = replay.clone();
            VoiceService::new(Some(stt), None)
        });
        let connection = WsConnection {
            id: WsConnectionId::new(1),
            caller: Caller::Browser {
                user_id: "voice-fixture-user".into(),
            },
            sender: replay.clone(),
        };
        if matches!(id, "stop" | "toggle_off") {
            attached
                .set_speech(connection.id, "voice-fixture-session", true)
                .await;
        }
        let voice = VoiceWs::new(replay.clone(), attached.clone(), service);
        let operation = voice
            .claims()
            .iter()
            .find(|claim| claim.message_type == case["operation"])
            .unwrap_or_else(|| panic!("{id}: unclaimed operation"))
            .message_type;
        voice
            .handle(&connection, operation, case["request"].clone())
            .await
            .unwrap_or_else(|error| panic!("{id}: {error:?}"));
        assert_trace(
            id,
            std::mem::take(&mut *replay.trace.lock().unwrap()),
            trace.clone(),
        );
        assert_eq!(
            attached.is_voice_mode("voice-fixture-session"),
            case["voice_mode_after"].as_bool().unwrap(),
            "{id}"
        );
    }
}
