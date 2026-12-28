use std::convert::Infallible;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::routing::post;
use futures_util::stream;
use tokio::net::TcpListener;

use super::audio::Task;
use super::openai::{self, AudioRequest};
use super::upload::{self, AudioFile, UploadError};
use super::{configured_status, upload_error};

#[test]
fn voice_status_preserves_tts_provider_refusal_reasons() {
    for (provider, reason) in [
        ("crane", "Crane requires a nonempty reference transcript"),
        ("chatterbox", "Unknown TTS provider: chatterbox"),
        ("other", "Unknown TTS provider: other"),
    ] {
        let values = serde_json::Map::from_iter([
            ("voice.enabled".into(), true.into()),
            ("voice.tts_enabled".into(), true.into()),
            ("voice.tts_provider".into(), provider.into()),
        ]);
        let status = configured_status(None, &values);
        assert_eq!(status["tts_provider"], provider);
        assert_eq!(status["tts_available"], false);
        assert_eq!(status["tts_reason"], reason, "provider {provider}");
    }
}

#[test]
fn voice_status_reports_unprovisioned_local_speech_without_a_path() {
    const REFERENCE: &str = "/synthetic/local-voice-status-marker.wav";
    let values = serde_json::Map::from_iter([
        ("voice.enabled".into(), true.into()),
        ("voice.tts_enabled".into(), true.into()),
        ("voice.tts_provider".into(), "local".into()),
        ("voice.tts_reference_audio".into(), REFERENCE.into()),
    ]);
    let status = configured_status(None, &values);
    assert_eq!(status["tts_provider"], "local");
    assert_eq!(status["tts_available"], false);
    assert!(!status.to_string().contains(REFERENCE));
    assert_eq!(
        status["tts_reason"],
        "Local speech engine is not provisioned"
    );
}

#[tokio::test]
async fn total_upload_budget_includes_ignored_and_duplicate_files() {
    const MIB: usize = 1024 * 1024;
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("multipart/form-data; boundary=bounded"),
    );
    let audio = Bytes::from(vec![b'a'; MIB]);
    for extra_name in ["ignored", "file"] {
        let mut frames = Vec::new();
        for name in std::iter::once("file").chain(std::iter::repeat_n(extra_name, 9)) {
            frames.push(Bytes::from(format!(
                "--bounded\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"a.webm\"\r\n\r\n"
            )));
            frames.push(audio.clone());
            frames.push(Bytes::from_static(b"\r\n"));
        }
        frames.push(Bytes::from_static(b"--bounded--\r\n"));
        let body = Body::from_stream(stream::iter(frames.into_iter().map(Ok::<_, Infallible>)));
        let Err(error @ UploadError::RequestTooLarge(_)) = upload::read(&headers, body, MIB).await
        else {
            panic!("{extra_name} parts must count toward the total request budget");
        };
        assert_eq!(upload_error(error).status(), StatusCode::PAYLOAD_TOO_LARGE);
    }
}

#[tokio::test]
async fn provider_deadline_covers_a_response_that_keeps_sending_bytes() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("listen");
    let address = listener.local_addr().expect("listen address");
    let router = Router::new().route("/audio/transcriptions", post(slow_response));
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let endpoint = format!("http://{address}");
    let request = |timeout| AudioRequest {
        endpoint: &endpoint,
        timeout,
        key: None,
        task: Task::Transcribe,
        model: "fixture-model",
        language: None,
        prompt: None,
        file: AudioFile {
            filename: "audio.webm".into(),
            content_type: "audio/webm".into(),
            bytes: vec![1, 2, 3],
        },
    };
    let result = openai::execute(request(Duration::from_millis(400))).await;
    let control = openai::execute(request(Duration::from_secs(5))).await;
    server.abort();
    assert!(result.is_err(), "the whole response must fit the deadline");
    assert!(matches!(control, Ok(output) if output.text == "aaaaaaaa"));
}

async fn slow_response() -> Body {
    let chunks = stream::unfold(0_u8, |part| async move {
        let chunk = match part {
            0 => b"{\"text\":\"".as_slice(),
            1..=8 => b"a",
            9 => b"\"}",
            _ => return None,
        };
        if part != 0 {
            tokio::time::sleep(Duration::from_millis(75)).await;
        }
        Some((Ok::<_, Infallible>(Bytes::from_static(chunk)), part + 1))
    });
    Body::from_stream(chunks)
}
