use std::sync::Arc;
use std::time::{Duration, Instant};

use gobby_core::child::Captured;
use tokio::sync::{Mutex, oneshot};

use super::{
    Cleanup, RunOutcome, SttError, TranscribeRequest, TranscriptSegment, Transcription,
    TranscriptionTask, decode_output, infer_pcm,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "accuracy_tests.rs"]
mod accuracy;

fn request(deadline: Instant) -> TranscribeRequest<'static> {
    TranscribeRequest {
        audio: &[],
        mime_type: "audio/wav",
        task: TranscriptionTask::Translate,
        language: Some("fr"),
        prompt: Some("bonjour"),
        deadline,
    }
}

fn transcript() -> Transcription {
    Transcription {
        text: "Hello".into(),
        segments: vec![TranscriptSegment {
            text: "Hello".into(),
            start: Some(0.5),
            end: Some(1.25),
        }],
        language: Some("fr".into()),
        task: TranscriptionTask::Translate,
    }
}

#[tokio::test]
async fn decoded_pcm_reaches_dormant_whisper() {
    let pcm = [0x00, 0x80, 0x00, 0x00, 0x00, 0x40];
    let decoded = decode_output(exited(0, &pcm, 6, Cleanup::Confirmed), 6).unwrap();
    let slot = Arc::new(Mutex::new(()));
    let result = infer_pcm(
        &slot,
        decoded,
        request(Instant::now() + Duration::from_secs(5)),
        |samples, options| {
            assert_eq!(samples, [-1.0, 0.0, 0.5]);
            assert_eq!(options.task, TranscriptionTask::Translate);
            assert_eq!(options.language.as_deref(), Some("fr"));
            assert_eq!(options.prompt.as_deref(), Some("bonjour"));
            Ok(transcript())
        },
    )
    .await;
    assert_eq!(result, Ok(transcript()));
}

#[tokio::test]
async fn expired_inference_cannot_publish() {
    let slot = Arc::new(Mutex::new(()));
    let caller_slot = Arc::clone(&slot);
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let caller = tokio::spawn(async move {
        infer_pcm(
            &caller_slot,
            vec![0, 0],
            request(Instant::now() + Duration::from_secs(1)),
            move |_, _| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(transcript())
            },
        )
        .await
    });

    started_rx
        .await
        .expect("inference worker started before expiry");
    let result = tokio::time::timeout(Duration::from_secs(5), caller)
        .await
        .expect("expired caller returned while its worker was blocked")
        .unwrap();
    assert_eq!(result, Err(SttError::Timeout));
    assert!(
        slot.try_lock().is_err(),
        "blocking worker released its slot early"
    );
    release_tx.send(()).unwrap();
    let _released = tokio::time::timeout(Duration::from_secs(5), slot.lock())
        .await
        .expect("worker released its slot after returning");
}

fn exited(code: i32, stdout: &[u8], stdout_total: u64, cleanup: Cleanup) -> RunOutcome {
    RunOutcome::Exited {
        code,
        capture: Captured {
            stdout: stdout.to_vec(),
            stdout_total,
            ..Captured::default()
        },
        cleanup,
    }
}

#[test]
fn keeps_complete_aligned_pcm_at_the_limit() {
    let pcm = [0, 0, 0xff, 0x7f];
    let result = decode_output(exited(0, &pcm, 4, Cleanup::Confirmed), 4);
    assert_eq!(result.expect("complete PCM retained"), pcm);
}

#[test]
fn refuses_empty_odd_and_truncated_pcm() {
    for (stdout, total) in [(&[][..], 0), (&[1][..], 1), (&[0, 0, 0, 0][..], 6)] {
        assert!(matches!(
            decode_output(exited(0, stdout, total, Cleanup::Confirmed), 4),
            Err(SttError::InvalidAudio)
        ));
    }
}

#[test]
fn child_failure_timeout_and_incomplete_cleanup_release_no_pcm() {
    let pcm = [0, 0];
    assert!(matches!(
        decode_output(exited(1, &pcm, 2, Cleanup::Confirmed), 4),
        Err(SttError::InvalidAudio)
    ));
    assert!(matches!(
        decode_output(exited(0, &pcm, 2, Cleanup::Unconfirmed), 4),
        Err(SttError::Unavailable)
    ));
    assert!(matches!(
        decode_output(
            RunOutcome::TimedOut {
                capture: Captured {
                    stdout: pcm.to_vec(),
                    stdout_total: 2,
                    ..Captured::default()
                },
                cleanup: Cleanup::Confirmed,
            },
            4,
        ),
        Err(SttError::Timeout)
    ));
}
