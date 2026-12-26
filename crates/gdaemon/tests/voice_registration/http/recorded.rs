//! Replay the Python HTTP corpus at the native front door.

use std::sync::atomic::{AtomicUsize, Ordering};

use base64::{Engine, engine::general_purpose::STANDARD};
use gobby_voice::stt::TranscriptSegment;
use sha2::{Digest, Sha256};

use super::*;

const CORPUS: &str = include_str!("../../../../../tests/contracts/voice/cases.json");

#[cfg(unix)]
#[tokio::test]
async fn short_and_undecodable_audio_keep_the_same_http_400() {
    use std::os::unix::fs::PermissionsExt;

    let decoder = tempfile::tempdir().unwrap();
    let ffmpeg = decoder.path().join("ffmpeg");
    std::fs::write(&ffmpeg, "#!/bin/sh\n/bin/cat > /dev/null\nexit 1\n").unwrap();
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o700)).unwrap();
    let engine: Arc<dyn SttEngine> = Arc::from(
        gobby_voice::stt::whisper_engine(decoder.path(), &[decoder.path().into()]).unwrap(),
    );
    let mut services = Extensions::new();
    services.insert(engine);
    let epoch = active_config(json!({"voice.enabled": true, "voice.stt_enabled": true}));
    let mut fixture = voice_http_fixture_with_services(None, epoch, services, |state| state).await;
    let grant = status_grant(AiCapability::Daemon {});
    let audio = [b'x'; 200];
    for length in [199, 200] {
        let reply = submit_audio(
            &fixture,
            &grant,
            Some(&audio[..length]),
            &[("provider", "whisper")],
        )
        .await;
        assert_eq!(reply.status(), StatusCode::BAD_REQUEST, "{length} bytes");
        assert_eq!(
            status_json(reply).await,
            json!({"error": "Audio is too short or invalid", "text": ""}),
            "{length} bytes"
        );
    }
    assert_eq!(fixture.requests.try_recv(), Err(TryRecvError::Empty));
}

struct RecordedStt {
    case: &'static str,
    calls: AtomicUsize,
}

impl SttEngine for RecordedStt {
    fn is_available(&self) -> bool {
        self.case != "local_unavailable"
    }

    fn transcribe<'a>(
        &'a self,
        request: TranscribeRequest<'a>,
    ) -> BoxFut<'a, Result<Transcription, SttError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::Relaxed);
            assert_eq!(request.audio, b"synthetic audio");
            assert_eq!(request.mime_type, "audio/webm");
            assert_eq!(request.task, TranscriptionTask::Transcribe);
            assert_eq!(request.language, None);
            assert_eq!(request.prompt, None);
            match self.case {
                "http_timeout" => std::future::pending().await,
                "http_success" => Ok(Transcription {
                    text: "Synthetic transcription.".into(),
                    language: Some("en".into()),
                    segments: vec![TranscriptSegment {
                        text: "Synthetic transcription.".into(),
                        start: Some(0.0),
                        end: Some(1.25),
                    }],
                    task: request.task,
                }),
                _ => panic!("unexpected local dispatch for {}", self.case),
            }
        })
    }
}

#[tokio::test]
async fn local_whisper_unavailable_preserves_the_structured_error() {
    let local = Arc::new(RecordedStt {
        case: "local_unavailable",
        calls: AtomicUsize::new(0),
    });
    let mut services = Extensions::new();
    services.insert(local.clone() as Arc<dyn SttEngine>);
    let epoch = active_config(json!({"voice.enabled": true, "voice.stt_enabled": true}));
    let mut fixture = voice_http_fixture_with_services(None, epoch, services, |state| state).await;
    let grant = status_grant(AiCapability::Daemon {});
    let reply = submit_audio(
        &fixture,
        &grant,
        Some(b"synthetic audio"),
        &[("provider", "whisper"), ("model", "base")],
    )
    .await;
    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        status_json(reply).await,
        json!({
            "error": "Whisper is unavailable",
            "text": "",
            "code": "provider_unavailable",
            "capability": "audio_transcribe",
            "provider": "whisper",
            "model": "base",
            "reason": "Whisper is unavailable",
        })
    );
    assert_eq!(local.calls.load(Ordering::Relaxed), 0);
    assert_eq!(fixture.requests.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test]
async fn recorded_http_cases() {
    let corpus: Value = serde_json::from_str(CORPUS).unwrap();
    let grant = status_grant(AiCapability::Daemon {});
    let cases = corpus["cases"].as_array().unwrap();
    for case in cases.iter().filter(|case| case["kind"] == "http") {
        let id = case["id"].as_str().unwrap();
        let request = &case["request"];
        let mut expected = case["trace"].as_array().unwrap().clone();
        let (seen, mut remote_calls) = unbounded_channel();
        let remote = listen(audio_provider_router(seen, StatusCode::SERVICE_UNAVAILABLE)).await;
        let binding = audio_binding("remote-stt", remote.address, false);
        let local_case = match id {
            "http_success" => "http_success",
            "http_timeout" => "http_timeout",
            "http_status"
            | "http_missing_file"
            | "http_limit"
            | "http_selection_error"
            | "http_no_config"
            | "http_upstream_failure"
            | "http_provider_unavailable" => "",
            _ => panic!("unhandled HTTP corpus row {id}"),
        };
        let local = Arc::new(RecordedStt {
            case: local_case,
            calls: AtomicUsize::new(0),
        });
        let mut services = Extensions::new();
        if !local_case.is_empty() {
            services.insert(local.clone() as Arc<dyn SttEngine>);
        }
        let epoch = match id {
            "http_no_config" => active_config(json!({})),
            "http_success" | "http_timeout" => active_config(json!({
                "voice.enabled": true,
                "voice.stt_enabled": true,
                "voice.transcription_timeout_seconds": 0.1,
            })),
            "http_status" => active_config(json!({
                "voice.enabled": true,
                "voice.stt_enabled": true,
                "voice.tts_enabled": true,
                "voice.tts_provider": "crane",
                "voice.tts_reference_text": REFERENCE_TEXT,
                "voice.openai_compatible_audio": [binding],
            })),
            _ => audio_config(if id == "http_limit" { 4 } else { 32 }, &[binding]),
        };
        let mut fixture =
            voice_http_fixture_with_services(None, epoch, services, |state| state).await;
        let path = request["path"].as_str().unwrap();
        let reply = if request["method"] == "GET" {
            assert_eq!(path, STATUS_PATH, "{id}");
            let query = &request["query"];
            fixture
                .send(
                    Request::get(format!(
                        "{path}?want_stt={}&want_tts={}",
                        query["want_stt"], query["want_tts"]
                    )),
                    Body::empty(),
                    Some(&fixture.key),
                    Some(&grant),
                )
                .await
        } else {
            assert_eq!(request["method"], "POST", "{id}");
            assert_eq!(path, TRANSCRIBE, "{id}");
            let file = &request["file"];
            let audio = file.as_object().map(|_| {
                let audio = STANDARD.decode(file["base64"].as_str().unwrap()).unwrap();
                assert_eq!(file["size"], audio.len(), "{id}");
                assert_eq!(
                    file["sha256"],
                    format!("{:x}", Sha256::digest(&audio)),
                    "{id}"
                );
                assert_eq!(file["filename"], "fixture.webm", "{id}");
                assert_eq!(file["mime_type"], "audio/webm", "{id}");
                audio
            });
            let fields: Vec<_> = request["form"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(name, value)| (name.as_str(), value.as_str().unwrap()))
                .collect();
            submit_audio(&fixture, &grant, audio.as_deref(), &fields).await
        };
        assert_eq!(
            reply.headers().get(SERVED_BY_HEADER),
            Some(&HeaderValue::from_static("gdaemon")),
            "{id}"
        );
        match id {
            "http_status" => {
                // The Python recorder enabled both readiness probes. Here the native
                // HTTP boundary runs without a provisioned speech runtime.
                let status = &mut expected[0]["payload"];
                status["stt_available"] = json!(false);
                status["stt_reason"] = json!("STT runtime unavailable");
                status["tts_available"] = json!(false);
                status["tts_reason"] = json!("TTS runtime unavailable");
            }
            "http_provider_unavailable" => {
                // The recorder injects a structured adapter exception. With an actual
                // OpenAI-compatible HTTP 503, both adapters return generic upstream failure.
                expected = vec![json!({
                    "phase": "http:500",
                    "payload": {"error": "Transcription failed", "text": ""}
                })];
            }
            _ => {}
        }
        let actual = vec![json!({
            "phase": format!("http:{}", reply.status().as_u16()),
            "payload": status_json(reply).await,
        })];
        assert_eq!(actual, expected, "{id}");

        let adapter_calls = case["adapter_calls"].as_array().unwrap();
        let calls: Vec<_> = std::iter::from_fn(|| remote_calls.try_recv().ok()).collect();
        let local_count = local.calls.load(Ordering::Relaxed);
        assert_eq!(calls.len() + local_count, adapter_calls.len(), "{id}");
        for ((method, path, body), record) in calls.iter().zip(adapter_calls) {
            assert_eq!(*method, Method::POST, "{id}");
            assert_eq!(record["capability"], "audio_transcribe", "{id}");
            assert_eq!(path, "/v1/audio/transcriptions", "{id}");
            let form = std::str::from_utf8(body).unwrap();
            let audio = STANDARD.decode(record["base64"].as_str().unwrap()).unwrap();
            assert!(
                body.windows(audio.len()).any(|window| window == audio),
                "{id}"
            );
            assert!(form.contains("filename=\"fixture.webm\""), "{id}");
            assert!(form.contains("audio/webm"), "{id}");
            if let Some(model) = record["model"].as_str() {
                assert!(form.contains(model), "{id}");
            }
        }
        assert_eq!(
            fixture.requests.try_recv(),
            Err(TryRecvError::Empty),
            "{id}"
        );
    }
}
