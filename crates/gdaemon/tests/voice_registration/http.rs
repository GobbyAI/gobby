//! Voice status and multipart HTTP parity through the native front door.

#[path = "http/recorded.rs"]
mod recorded;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::header::{CONTENT_TYPE, HeaderValue, LOCATION};
use axum::http::{Method, Request, Response, StatusCode};
use bytes::Bytes;
use gobby_core::admission::AgentClaims;
use gobby_core::deployment::deployment_token;
use gobby_core::family::{ConfigEpoch, Extensions};
use gobby_core::grant::AiCapability;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::health::SERVED_BY_HEADER;
use gobby_voice::stt::{SttEngine, SttError, TranscribeRequest, Transcription, TranscriptionTask};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::time::Instant;

use super::{
    REFERENCE_TEXT, STATUS_MACHINE, STATUS_PATH, STATUS_PROJECT, StatusFixture, bound_status,
    listen, status_grant, status_json, voice_http_fixture, voice_http_fixture_in,
    voice_http_fixture_with_services,
};

const TRANSCRIBE: &str = "/api/voice/transcribe";
const BOUNDARY: &str = "voice-http-fixture";
const MULTIPART: &str = "multipart/form-data; boundary=voice-http-fixture";

fn active_config(values: Value) -> ConfigEpoch {
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values.as_object().expect("fixture config object").clone()),
    }
}

fn voice_config(max_bytes: usize, provider: SocketAddr) -> ConfigEpoch {
    audio_config(max_bytes, &[audio_binding("remote-stt", provider, false)])
}

fn audio_config(max_bytes: usize, bindings: &[Value]) -> ConfigEpoch {
    active_config(json!({
        "voice.enabled": true,
        "voice.stt_enabled": false,
        "voice.tts_enabled": false,
        "voice.openai_compatible_audio": bindings,
        "chat.attachment_max_file_bytes": max_bytes,
    }))
}

fn audio_binding(provider: &str, address: SocketAddr, translate: bool) -> Value {
    json!({
        "provider": provider,
        "url": format!("http://{address}/v1"),
        "model": "remote-audio-model",
        "transcription_enabled": true,
        "translation_enabled": translate,
    })
}

fn multipart(audio: Option<&[u8]>, fields: &[(&str, &str)]) -> Body {
    let mut body = Vec::new();
    if let Some(audio) = audio {
        let prefix = format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"fixture.webm\"\r\n\
             Content-Type: audio/webm\r\n\r\n"
        );
        body.extend_from_slice(prefix.as_bytes());
        body.extend_from_slice(audio);
        body.extend_from_slice(b"\r\n");
    }
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    Body::from(body)
}

async fn transcribe(fixture: &StatusFixture, grant: &str, audio: Option<&[u8]>) -> Response<Body> {
    submit_audio(fixture, grant, audio, &[]).await
}

async fn submit_audio(
    fixture: &StatusFixture,
    grant: &str,
    audio: Option<&[u8]>,
    fields: &[(&str, &str)],
) -> Response<Body> {
    fixture
        .send(
            Request::post(TRANSCRIBE).header(CONTENT_TYPE, MULTIPART),
            multipart(audio, fields),
            Some(&fixture.key),
            Some(grant),
        )
        .await
}

#[tokio::test]
async fn scoped_status_reports_full_audio_capabilities() {
    let config = voice_config(4, ([127, 0, 0, 1], 9).into());
    let mut fixture = voice_http_fixture(None, config, |state| state).await;
    let grant = status_grant(AiCapability::Daemon {});
    let reply = fixture
        .send(
            Request::get(format!("{STATUS_PATH}?want_stt=1&want_tts=no")),
            Body::empty(),
            Some(&fixture.key),
            Some(&grant),
        )
        .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        reply.headers().get(SERVED_BY_HEADER),
        Some(&HeaderValue::from_static("gdaemon"))
    );
    assert_eq!(
        status_json(reply).await,
        json!({
            "enabled": true,
            "stt_enabled": false,
            "stt_available": false,
            "stt_reason": "STT disabled in config",
            "whisper_model": "base",
            "stt_warmup_status": "idle",
            "stt_warmup_error": "",
            "tts_enabled": false,
            "tts_warmup_status": "idle",
            "tts_warmup_error": "",
            "voice_ready": false,
            "voice_loading": false,
            "tts_provider": "crane",
            "tts_available": false,
            "tts_reason": "TTS disabled in config",
            "tts_backend_kind": "embedded",
            "tts_capabilities": {
                "supports_reference_audio": false,
                "supports_reference_text": false,
                "supports_streaming": false,
                "supports_voice_cloning": false,
            },
            "transcription_enabled": true,
            "translation_enabled": false,
        })
    );

    let invalid = fixture
        .send(
            Request::get(format!("{STATUS_PATH}?want_stt=invalid")),
            Body::empty(),
            Some(&fixture.key),
            Some(&grant),
        )
        .await;
    assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let invalid = status_json(invalid).await;
    assert_eq!(invalid["detail"][0]["type"], json!("bool_parsing"));
    assert_eq!(invalid["detail"][0]["loc"], json!(["query", "want_stt"]));
    assert_eq!(fixture.requests.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn voice_status_reports_unsafe_whisper_cache_permissions() {
    use std::fs::{self, DirBuilder, Permissions};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let cache = home.join("models/whisper");
    DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&cache)
        .unwrap();
    fs::set_permissions(&cache, Permissions::from_mode(0o755)).unwrap();

    let engine = gobby_voice::stt::daemon_whisper_engine(&home, &[]).unwrap();
    let config = active_config(json!({"voice.enabled": true, "voice.stt_enabled": true}));
    let mut services = Extensions::new();
    services.insert(Arc::<dyn SttEngine>::from(engine));
    let mut fixture = voice_http_fixture_with_services(None, config, services, |state| state).await;
    let grant = status_grant(AiCapability::Daemon {});
    let reply = fixture
        .send(
            Request::get(STATUS_PATH),
            Body::empty(),
            Some(&fixture.key),
            Some(&grant),
        )
        .await;

    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        status_json(reply).await["stt_reason"],
        "Whisper cache folder permissions are unsafe. Restrict access to the daemon user."
    );
    assert_eq!(
        fs::metadata(cache).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(fixture.requests.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test]
async fn transcribe_missing_file_matches_fastapi() {
    let mut fixture = voice_http_fixture(
        Some(bound_status()),
        voice_config(4, ([127, 0, 0, 1], 9).into()),
        |state| state,
    )
    .await;
    let grant = status_grant(AiCapability::Daemon {});
    let reply = transcribe(&fixture, &grant, None).await;
    assert_eq!(reply.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        status_json(reply).await,
        json!({"detail": [{"type": "missing", "loc": ["body", "file"], "msg": "Field required", "input": null}]})
    );
    assert_eq!(fixture.requests.try_recv(), Err(TryRecvError::Empty));
}

type ProviderCall = (Method, String, Bytes);

#[derive(Clone)]
struct AudioProvider {
    seen: UnboundedSender<ProviderCall>,
    status: StatusCode,
}

fn audio_provider_router(seen: UnboundedSender<ProviderCall>, status: StatusCode) -> Router {
    Router::new()
        .fallback(audio_provider)
        .with_state(AudioProvider { seen, status })
}

async fn audio_provider(
    State(provider): State<AudioProvider>,
    request: Request<Body>,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, 3 * 1024 * 1024)
        .await
        .expect("fixture upload");
    provider
        .seen
        .send((parts.method, parts.uri.path().to_owned(), bytes))
        .expect("fixture provider observer");
    let mut reply = Response::builder()
        .status(provider.status)
        .header(CONTENT_TYPE, "application/json");
    if provider.status.is_redirection() {
        reply = reply.header(LOCATION, "/must-not-follow");
    }
    let payload = if provider.status.is_success() {
        json!({"text": REFERENCE_TEXT})
    } else {
        json!({"error": "fixture-upstream-detail"})
    };
    reply
        .body(Body::from(payload.to_string()))
        .expect("fixture provider reply")
}

#[tokio::test]
async fn bounded_upload_and_fastapi_envelopes() {
    let (seen, mut calls) = unbounded_channel();
    let provider = listen(audio_provider_router(seen, StatusCode::OK)).await;
    let limit = 2 * 1024 * 1024 + 1;
    let mut accepted = voice_http_fixture(
        Some(bound_status()),
        voice_config(limit, provider.address),
        |state| state,
    )
    .await;
    let mut refused = voice_http_fixture(
        Some(bound_status()),
        voice_config(limit - 1, provider.address),
        |state| state,
    )
    .await;
    let audio = vec![b'x'; limit];
    let grant = status_grant(AiCapability::Daemon {});
    let at_limit = transcribe(&accepted, &grant, Some(&audio)).await;
    let over_limit = transcribe(&refused, &grant, Some(&audio)).await;
    assert_eq!(
        [at_limit.status(), over_limit.status()],
        [StatusCode::OK, StatusCode::PAYLOAD_TOO_LARGE]
    );
    assert_eq!(
        status_json(over_limit).await,
        json!({"detail": format!("Audio exceeds {} byte limit", limit - 1)})
    );
    assert_eq!(
        status_json(at_limit).await,
        json!({
            "text": REFERENCE_TEXT, "segments": [], "language": null, "task": "transcribe",
            "bytes": limit, "content_type": "audio/webm", "capability": "audio_transcribe",
            "provider": "remote-stt", "model": "remote-audio-model"
        })
    );
    let (method, path, body) = calls.try_recv().expect("one provider upload at the limit");
    assert_eq!(
        (method, path.as_str()),
        (Method::POST, "/v1/audio/transcriptions")
    );
    assert!(body.windows(audio.len()).any(|window| window == audio));
    assert!(matches!(calls.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(accepted.requests.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(refused.requests.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test]
async fn native_http_transcribes_with_the_context_engine() {
    struct FixtureStt;

    impl SttEngine for FixtureStt {
        fn is_available(&self) -> bool {
            true
        }

        fn transcribe<'a>(
            &'a self,
            request: TranscribeRequest<'a>,
        ) -> BoxFut<'a, Result<Transcription, SttError>> {
            Box::pin(async move {
                assert_eq!(request.audio, b"fixture audio");
                assert_eq!(request.language, Some("fr"));
                assert_eq!(request.task, TranscriptionTask::Transcribe);
                Ok(Transcription {
                    text: "Fixture transcript.".into(),
                    language: Some("fr".into()),
                    segments: Vec::new(),
                    task: request.task,
                })
            })
        }
    }

    let mut services = Extensions::new();
    services.insert(Arc::new(FixtureStt) as Arc<dyn SttEngine>);
    let epoch = active_config(json!({"voice.enabled": true, "voice.stt_enabled": true}));
    let fixture = voice_http_fixture_with_services(None, epoch, services, |state| state).await;
    let grant = status_grant(AiCapability::Daemon {});
    let reply = submit_audio(
        &fixture,
        &grant,
        Some(b"fixture audio"),
        &[("provider", "whisper"), ("language", "fr")],
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let result = status_json(reply).await;
    assert_eq!(result["text"], "Fixture transcript.");
    assert_eq!(result["provider"], "whisper");
    assert_eq!(result["model"], "base");

    let epoch = active_config(json!({"voice.enabled": true, "voice.stt_enabled": true}));
    let fixture = voice_http_fixture(None, epoch, |state| state).await;
    let unavailable = submit_audio(
        &fixture,
        &grant,
        Some(b"fixture audio"),
        &[("provider", "whisper")],
    )
    .await;
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn expired_local_transcription_never_reaches_remote_fallback() {
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct StalledStt(AtomicBool);

    impl SttEngine for StalledStt {
        fn is_available(&self) -> bool {
            true
        }

        fn transcribe<'a>(
            &'a self,
            request: TranscribeRequest<'a>,
        ) -> BoxFut<'a, Result<Transcription, SttError>> {
            Box::pin(async move {
                if request.audio == b"stalled local fetch" {
                    tokio::time::pause();
                    tokio::time::sleep_until(request.deadline.into()).await;
                    tokio::time::resume();
                    self.0.store(true, Ordering::Relaxed);
                }
                Err(SttError::Unavailable)
            })
        }
    }

    let (seen, mut calls) = unbounded_channel();
    let remote = listen(audio_provider_router(seen, StatusCode::OK)).await;
    let config = active_config(json!({
        "voice.enabled": true,
        "voice.stt_enabled": true,
        "voice.transcription_timeout_seconds": 1.0,
        "voice.openai_compatible_audio": [audio_binding("fixture", remote.address, true)],
    }));
    let engine = Arc::new(StalledStt::default());
    let mut services = Extensions::new();
    services.insert(engine.clone() as Arc<dyn SttEngine>);
    let fixture = voice_http_fixture_with_services(None, config, services, |state| state).await;
    let grant = status_grant(AiCapability::Daemon {});

    let available = transcribe(&fixture, &grant, Some(b"early local fetch failure")).await;
    assert_eq!(available.status(), StatusCode::OK);
    assert_eq!(calls.try_recv().unwrap().1, "/v1/audio/transcriptions");

    let expired = transcribe(&fixture, &grant, Some(b"stalled local fetch")).await;
    assert!(engine.0.load(Ordering::Relaxed));
    assert_eq!(expired.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(matches!(calls.try_recv(), Err(TryRecvError::Empty)));
}

#[tokio::test]
async fn early_local_failure_expires_while_fallback_rechecks_the_epoch() {
    struct UnavailableStt {
        started: Arc<Notify>,
        pool_held: Arc<Notify>,
        deadline: UnboundedSender<Instant>,
    }

    impl SttEngine for UnavailableStt {
        fn is_available(&self) -> bool {
            true
        }

        fn transcribe<'a>(
            &'a self,
            request: TranscribeRequest<'a>,
        ) -> BoxFut<'a, Result<Transcription, SttError>> {
            Box::pin(async move {
                self.started.notify_one();
                self.pool_held.notified().await;
                let deadline = request.deadline.into();
                assert!(Instant::now() < deadline);
                self.deadline.send(deadline).unwrap();
                Err(SttError::Unavailable)
            })
        }
    }

    let Some(database) = tokio::task::spawn_blocking(crate::fixture_database::ready_database)
        .await
        .unwrap()
    else {
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-voice-fallback-deadline-test".into(),
                acquire_timeout: Duration::from_secs(60),
            },
        )
        .unwrap(),
    );
    let (seen, mut calls) = unbounded_channel();
    let remote = listen(audio_provider_router(seen, StatusCode::OK)).await;
    let config = active_config(json!({
        "voice.enabled": true,
        "voice.stt_enabled": true,
        "voice.transcription_timeout_seconds": 30.0,
        "voice.openai_compatible_audio": [audio_binding("fixture", remote.address, true)],
    }));
    let state = json!({
        "desired_values": {},
        "active_values": &*config.active_values,
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {},
    });
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO config_active_state (deployment_token, revision, state)
             VALUES ($1, $2, $3::text::jsonb)",
            &[
                &deployment_token(home.path()),
                &config.revision,
                &state.to_string(),
            ],
        )
        .await
        .unwrap();

    let started = Arc::new(Notify::new());
    let pool_held = Arc::new(Notify::new());
    let (deadline, mut returned_deadline) = unbounded_channel();
    let mut services = Extensions::new();
    services.insert(Arc::new(UnavailableStt {
        started: Arc::clone(&started),
        pool_held: Arc::clone(&pool_held),
        deadline,
    }) as Arc<dyn SttEngine>);
    let fixture = voice_http_fixture_in(
        home,
        Some(Arc::clone(&pool)),
        None,
        config,
        services,
        |state| state,
    )
    .await;
    let grant = status_grant(AiCapability::Daemon {});
    let request = transcribe(&fixture, &grant, Some(b"early local failure"));
    let expire_during_epoch_read = async {
        started.notified().await;
        // Initial binding is done. Hold both slots until the local fallback budget expires.
        let connections = tokio::try_join!(pool.get(), pool.get()).unwrap();
        pool_held.notify_one();
        let deadline = returned_deadline.recv().await.unwrap();
        tokio::time::pause();
        tokio::time::advance(deadline - Instant::now() + Duration::from_millis(1)).await;
        tokio::time::resume();
        drop(connections);
    };
    let (reply, ()) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(request, expire_during_epoch_read)
    })
    .await
    .expect("the fallback fixture completes after releasing its pool slots");

    assert_eq!(reply.status(), StatusCode::GATEWAY_TIMEOUT);
    assert!(matches!(calls.try_recv(), Err(TryRecvError::Empty)));
}

#[tokio::test]
async fn selection_fallback_and_secret_fail_closed() {
    let (seen_first, mut first_calls) = unbounded_channel();
    let (seen_second, mut second_calls) = unbounded_channel();
    let first = listen(audio_provider_router(seen_first, StatusCode::OK)).await;
    let second = listen(audio_provider_router(seen_second, StatusCode::OK)).await;
    let mut bindings = [
        audio_binding("first", first.address, true),
        audio_binding("second", second.address, true),
    ];
    bindings[0]["url"] = json!(format!("http://{}/v1///", first.address));
    let fixture = voice_http_fixture(Some(bound_status()), audio_config(32, &bindings), |state| {
        state
    })
    .await;
    let grant = status_grant(AiCapability::Daemon {});
    let language = ("language", "fr-FR");
    let prompt = ("prompt", "fixture vocabulary");
    for (capability, path) in [
        ("audio_transcribe", "/v1/audio/transcriptions"),
        ("audio_translate", "/v1/audio/translations"),
    ] {
        let reply = submit_audio(
            &fixture,
            &grant,
            Some(b"fixture audio"),
            &[("capability", capability), language, prompt],
        )
        .await;
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(
            reply.headers().get(SERVED_BY_HEADER),
            Some(&HeaderValue::from_static("gdaemon"))
        );
        let result = status_json(reply).await;
        assert_eq!(result["provider"], json!("first"));
        assert_eq!(result["capability"], json!(capability));
        let (method, observed_path, body) =
            first_calls.try_recv().expect("first available binding");
        assert_eq!((method, observed_path.as_str()), (Method::POST, path));
        let form = std::str::from_utf8(&body).expect("fixture multipart text");
        assert_eq!(
            form.contains("name=\"language\""),
            capability == "audio_transcribe"
        );
        assert_eq!(form.contains(language.1), capability == "audio_transcribe");
        assert!(form.contains(prompt.1));
        assert!(form.contains("verbose_json"));
        assert!(matches!(first_calls.try_recv(), Err(TryRecvError::Empty)));
        assert!(matches!(second_calls.try_recv(), Err(TryRecvError::Empty)));
    }

    bindings[1]["api_key"] = json!("$secret:voice-fixture-absent");
    let denied = voice_http_fixture(Some(bound_status()), audio_config(32, &bindings), |state| {
        state
    })
    .await;
    let reply = transcribe(&denied, &grant, Some(b"fixture audio")).await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(status_json(reply).await["text"], json!(""));
    assert!(matches!(first_calls.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(second_calls.try_recv(), Err(TryRecvError::Empty)));
}

#[tokio::test]
async fn provider_errors_keep_class_without_details() {
    let (seen_second, mut second_calls) = unbounded_channel();
    let second = listen(audio_provider_router(seen_second, StatusCode::OK)).await;
    let grant = status_grant(AiCapability::Daemon {});
    for status in [StatusCode::TEMPORARY_REDIRECT, StatusCode::BAD_GATEWAY] {
        let (seen_first, mut first_calls) = unbounded_channel();
        let first = listen(audio_provider_router(seen_first, status)).await;
        let bindings = [
            audio_binding("first", first.address, false),
            audio_binding("second", second.address, false),
        ];
        let fixture =
            voice_http_fixture(Some(bound_status()), audio_config(32, &bindings), |state| {
                state
            })
            .await;
        let reply = transcribe(&fixture, &grant, Some(b"fixture audio")).await;
        assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            status_json(reply).await,
            json!({"error": "Transcription failed", "text": ""})
        );
        let (_, path, _) = first_calls.try_recv().expect("one upstream attempt");
        assert_eq!(path, "/v1/audio/transcriptions");
        assert!(matches!(first_calls.try_recv(), Err(TryRecvError::Empty)));
        assert!(matches!(second_calls.try_recv(), Err(TryRecvError::Empty)));
    }
}

#[tokio::test]
async fn legacy_chatterbox_keys_parse_without_effect() {
    let base = json!({
        "voice.enabled": true,
        "voice.stt_enabled": false,
        "voice.tts_enabled": false,
        "voice.tts_provider": "chatterbox",
    });
    let mut with_legacy = base.clone();
    with_legacy["voice.tts_mps_memory_limit_gb"] = json!(8.0);
    with_legacy["voice.tts_temperature"] = json!(0.8);
    with_legacy["voice.tts_chatterbox_max_generation_tokens"] = json!(733);
    let grant = status_grant(AiCapability::Daemon {});
    let mut results = Vec::new();
    for config in [base, with_legacy] {
        let mut fixture =
            voice_http_fixture(Some(bound_status()), active_config(config), |state| state).await;
        let reply = fixture
            .send(
                Request::get(format!("{STATUS_PATH}?want_stt=no&want_tts=no")),
                Body::empty(),
                Some(&fixture.key),
                Some(&grant),
            )
            .await;
        assert_eq!(reply.status(), StatusCode::OK);
        assert_eq!(
            reply.headers().get(SERVED_BY_HEADER),
            Some(&HeaderValue::from_static("gdaemon"))
        );
        assert_eq!(fixture.requests.try_recv(), Err(TryRecvError::Empty));
        results.push(status_json(reply).await);
    }
    assert_eq!(results[0]["tts_provider"], json!("chatterbox"));
    assert_eq!(results[0], results[1]);
}

struct LiveProject;

impl CapabilityLiveness for LiveProject {
    fn try_is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(claims.project_id == STATUS_PROJECT) })
    }
}

#[tokio::test]
async fn confined_status_public_post_refused() {
    let browsers = Arc::new(BrowserTestingRegistry::new());
    let token = browsers.mint(
        "fixture-user",
        &AgentClaims {
            kind: "agent_run".into(),
            session_id: "voice-fixture-session".into(),
            project_id: STATUS_PROJECT.into(),
            machine_id: STATUS_MACHINE.into(),
            agent_run_id: Some("voice-fixture-run".into()),
            managed_execution_id: None,
            iat: 0,
            exp: 0,
        },
    );
    let mut fixture =
        voice_http_fixture(Some(bound_status()), ConfigEpoch::unpublished(), |state| {
            state.with_browser_testing(BrowserTestingOwner::Native, browsers, Arc::new(LiveProject))
        })
        .await;
    let cookie = format!("gobby_session={token}");
    let status = fixture
        .send(
            Request::get(STATUS_PATH).header("cookie", &cookie),
            Body::empty(),
            None,
            None,
        )
        .await;
    assert_eq!(status.status(), StatusCode::OK);
    assert_eq!(
        status.headers().get(SERVED_BY_HEADER),
        Some(&HeaderValue::from_static("gdaemon"))
    );
    let upload = fixture
        .send(
            Request::post(TRANSCRIBE).header("cookie", &cookie),
            Body::empty(),
            None,
            None,
        )
        .await;
    assert_eq!(upload.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        status_json(upload).await["code"],
        json!("browser_authority_refused")
    );
    assert_eq!(fixture.requests.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test]
async fn transcribe_refuses_stale_revision_before_provider_call() {
    let (seen, mut calls) = unbounded_channel();
    let provider = listen(audio_provider_router(seen, StatusCode::OK)).await;
    let epoch = voice_config(64, provider.address);
    let mut next_epoch = epoch.clone();
    next_epoch.revision += 1;
    let fixture = voice_http_fixture(Some(bound_status()), epoch, |state| state).await;
    let publisher = Arc::clone(&fixture.config_publisher);
    let grant = status_grant(AiCapability::Daemon {});
    let body = Body::from_stream(futures_util::stream::once(async move {
        assert!(
            publisher
                .reload(|| async { Ok::<_, std::convert::Infallible>(next_epoch) })
                .await
                .expect("fixture publishes a newer revision during upload")
        );
        to_bytes(multipart(Some(b"fixture audio"), &[]), 4096).await
    }));
    let reply = fixture
        .send(
            Request::post(TRANSCRIBE).header(CONTENT_TYPE, MULTIPART),
            body,
            Some(&fixture.key),
            Some(&grant),
        )
        .await;
    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(status_json(reply).await["text"], json!(""));
    assert!(matches!(calls.try_recv(), Err(TryRecvError::Empty)));

    let retried = transcribe(&fixture, &grant, Some(b"fixture audio")).await;
    assert_eq!(retried.status(), StatusCode::OK);
    calls
        .try_recv()
        .expect("fresh revision reaches the provider");
}
