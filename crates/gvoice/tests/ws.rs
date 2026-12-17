use std::sync::{Arc, Mutex};

use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsHandlerError, WsSchedule, WsSendRefused,
    WsSender,
};
use gobby_core::route_family::BoxFut;
use gobby_core::voice::AttachedVoice;
use gobby_voice::attached::AttachedSpeech;
use gobby_voice::ws::{VoiceTarget, VoiceWs, VoiceWsHost};
use serde_json::{Map, Value, json};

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

#[derive(Default)]
struct Host(Mutex<Vec<&'static str>>);

impl VoiceWsHost for Host {
    fn resolve(
        &self,
        connection: &WsConnection,
        conversation: Option<&str>,
    ) -> Option<VoiceTarget> {
        self.0.lock().unwrap().push("resolve");
        (connection.id == WsConnectionId::new(1)
            && matches!(conversation, None | Some("conversation")))
        .then(|| VoiceTarget {
            conversation_id: "conversation".into(),
            session_id: "session".into(),
        })
    }

    fn status(&self, want_stt: Option<bool>, want_tts: Option<bool>) -> Map<String, Value> {
        self.0.lock().unwrap().push("status");
        json!({"want_stt": want_stt, "want_tts": want_tts})
            .as_object()
            .unwrap()
            .clone()
    }

    fn prepare(&self, _want_stt: Option<bool>, _want_tts: Option<bool>) {
        self.0.lock().unwrap().push("prepare");
    }

    fn submit_transcript<'a>(
        &'a self,
        _connection: &'a WsConnection,
        _target: &'a VoiceTarget,
        _request_id: &'a str,
        _text: &'a str,
    ) -> BoxFut<'a, Result<(), WsHandlerError>> {
        self.0.lock().unwrap().push("submit");
        Box::pin(async { Ok(()) })
    }
}

fn connection(caller: Caller, sender: Arc<Socket>) -> WsConnection {
    WsConnection {
        id: WsConnectionId::new(1),
        caller,
        sender,
    }
}

fn fixture() -> (VoiceWs, Arc<AttachedSpeech>, Arc<Host>, Arc<Socket>) {
    let attached = Arc::new(AttachedSpeech::new(|_| None));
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
async fn five_voice_claims_replay_python() {
    let (voice, _, host, socket) = fixture();
    let connection = connection(
        Caller::Browser {
            user_id: "user".into(),
        },
        socket.clone(),
    );
    let claims = voice.claims();
    assert_eq!(claims.len(), 5);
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
        (
            "voice_audio",
            json!({"request_id": "two", "target_session_id": "foreign"}),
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
            json!({"type":"voice_status", "conversation_id":"conversation", "status":"voice_mode_off", "want_stt":false, "want_tts":false}),
            json!({"type":"voice_status", "conversation_id":"conversation", "status":"error", "request_id":"two", "error":"No audio data provided"}),
        ]
    );
    assert_eq!(
        *host.0.lock().unwrap(),
        [
            "resolve", "status", "resolve", "prepare", "status", "resolve", "status", "resolve",
            "resolve"
        ]
    );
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
    assert_eq!(claims.len(), 5);
    for claim in claims {
        let frame = json!({"conversation_id":"conversation", "enabled":true, "audio_data":"YQ=="});
        assert!(
            voice
                .handle(&connection, claim.message_type, frame)
                .await
                .is_err()
        );
    }
    assert!(host.0.lock().unwrap().is_empty());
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
    assert_eq!(*host.0.lock().unwrap(), ["resolve"]);
    assert!(socket.0.lock().unwrap().is_empty());
}
