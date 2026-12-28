//! Whisper readiness and input handling through the Voice engine contract.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use gobby_voice::stt::{SttError, TranscribeRequest, TranscriptionTask, whisper_engine};

#[cfg(unix)]
#[test]
fn probe_only_checks_runtime_dependency() {
    let fixture = tempfile::tempdir().expect("Whisper fixture directory");
    let home = fixture.path().join("gobby-home");
    let bin = fixture.path().join("bin");
    std::fs::create_dir(&bin).expect("fixture PATH directory");

    let ffmpeg = bin.join("ffmpeg");
    std::fs::write(&ffmpeg, "#!/bin/sh\nprintf started > \"$0.started\"\n")
        .expect("fixture FFmpeg executable");
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o700))
        .expect("mark fixture FFmpeg executable");

    let engine = whisper_engine(&home, std::slice::from_ref(&bin));
    assert!(
        engine.is_ok(),
        "construct Whisper with a startup PATH containing FFmpeg: {:?}",
        engine.as_ref().err()
    );
    let engine = engine.expect("Whisper constructor succeeded");
    assert!(engine.is_available(), "an executable FFmpeg is present");

    let missing = whisper_engine(&home, &[]).expect("construct Whisper with an empty startup PATH");
    assert!(
        !missing.is_available(),
        "an empty startup PATH has no FFmpeg"
    );
    assert!(
        !bin.join("ffmpeg.started").exists(),
        "readiness must not launch FFmpeg"
    );
    assert!(!home.exists(), "readiness must not create model state");
}

#[cfg(unix)]
#[tokio::test]
async fn rejects_short_audio_before_engine_work() {
    let fixture = tempfile::tempdir().expect("Whisper fixture directory");
    let home = fixture.path().join("gobby-home");
    let engine = whisper_engine(&home, &[]).expect("construct Whisper without FFmpeg");
    let audio = [0; 500];

    for (mime_type, minimum) in [
        ("audio/wav", 500),
        (" audio/x-wav ; codec=pcm", 500),
        ("audio/webm", 200),
        ("audio/ogg", 200),
    ] {
        for (length, expected) in [
            (minimum - 1, "speech-to-text audio is too short"),
            (minimum, "speech-to-text engine unavailable"),
        ] {
            let result = engine
                .transcribe(TranscribeRequest {
                    audio: &audio[..length],
                    mime_type,
                    task: TranscriptionTask::Transcribe,
                    language: None,
                    prompt: None,
                    deadline: Instant::now() + Duration::from_secs(30),
                })
                .await;
            assert_eq!(
                result.unwrap_err().to_string(),
                expected,
                "{mime_type}, {length} bytes"
            );
        }
    }
    assert!(!home.exists(), "these requests must not create model state");
}

#[cfg(unix)]
#[tokio::test]
async fn decode_refusal_reports_invalid_audio() {
    let fixture = tempfile::tempdir().expect("Whisper fixture directory");
    let home = fixture.path().join("gobby-home");
    let ffmpeg = fixture.path().join("ffmpeg");
    std::fs::write(&ffmpeg, "#!/bin/sh\n/bin/cat > \"$0.input\"\nexit 1\n")
        .expect("write a decoder that records stdin and refuses the audio");
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o700))
        .expect("mark fixture FFmpeg executable");

    let engine = whisper_engine(&home, &[fixture.path().to_path_buf()])
        .expect("construct Whisper with the fixture decoder");
    let audio = [b'x'; 500];
    let result = engine
        .transcribe(TranscribeRequest {
            audio: &audio,
            mime_type: "audio/wav",
            task: TranscriptionTask::Transcribe,
            language: None,
            prompt: None,
            deadline: Instant::now() + Duration::from_secs(30),
        })
        .await;

    assert_eq!(result, Err(SttError::InvalidAudio));
    assert_eq!(
        std::fs::read(fixture.path().join("ffmpeg.input")).expect("fixture decoder read stdin"),
        audio
    );
    assert!(!home.exists(), "decode refusal must precede model work");
}

#[cfg(unix)]
#[tokio::test]
async fn expired_request_does_not_launch_decoder() {
    let fixture = tempfile::tempdir().expect("Whisper fixture directory");
    let home = fixture.path().join("gobby-home");
    let ffmpeg = fixture.path().join("ffmpeg");
    std::fs::write(&ffmpeg, "#!/bin/sh\nprintf started > \"$0.started\"\n")
        .expect("fixture FFmpeg executable");
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o700))
        .expect("mark fixture FFmpeg executable");
    let engine = whisper_engine(&home, &[fixture.path().to_path_buf()])
        .expect("construct Whisper with the fixture decoder");

    let result = engine
        .transcribe(TranscribeRequest {
            audio: &[b'x'; 500],
            mime_type: "audio/wav",
            task: TranscriptionTask::Transcribe,
            language: None,
            prompt: None,
            deadline: Instant::now(),
        })
        .await;

    assert_eq!(result, Err(SttError::Timeout));
    assert!(!fixture.path().join("ffmpeg.started").exists());
}
