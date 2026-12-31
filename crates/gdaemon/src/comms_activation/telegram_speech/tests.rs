use std::future;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures_util::{StreamExt, stream};
use gobby_core::route_family::BoxFut;
use gobby_voice::engine::{EngineError, SpeechChunk, SpeechStream};

use super::*;

const PCM_LIMIT: usize = 25 * 1024 * 1024;
const SAMPLE_RATE: u32 = 24_000;
const SYNTHESIS_TIMEOUT: Duration = Duration::from_secs(30);
const OGG: &[u8] = b"OggSfixture";

struct FixtureEngine {
    requests: Mutex<Vec<String>>,
    reply: Mutex<Option<SpeechStream>>,
}

impl FixtureEngine {
    fn with_reply(reply: SpeechStream) -> Self {
        Self {
            requests: Mutex::default(),
            reply: Mutex::new(Some(reply)),
        }
    }

    fn chunks(chunks: Vec<Result<SpeechChunk, EngineError>>) -> Self {
        Self::with_reply(stream::iter(chunks).boxed())
    }
}

impl SpeechEngine for FixtureEngine {
    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        Box::pin(async { Ok(()) })
    }

    fn synthesize<'a>(&'a self, text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(text.to_owned());
            self.reply
                .lock()
                .unwrap()
                .take()
                .ok_or(EngineError::Unavailable)
        })
    }

    fn unload(&self) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }
}

fn chunk(pcm: impl Into<Bytes>, sample_rate: u32) -> Result<SpeechChunk, EngineError> {
    Ok(SpeechChunk {
        pcm: pcm.into(),
        sample_rate,
    })
}

fn unexpected_encode(
    _: Vec<u8>,
    _: u32,
    _: usize,
) -> future::Ready<Result<Vec<u8>, TelegramReplySpeechError>> {
    panic!("refused synthesis must not reach the encoder")
}

#[tokio::test]
async fn normalized_pcm_reaches_encoder_with_telegram_output_limit() {
    let engine = FixtureEngine::chunks(vec![
        chunk(Bytes::new(), 0),
        chunk(Bytes::from_static(&[1, 2]), SAMPLE_RATE),
        chunk(Bytes::new(), SAMPLE_RATE + 1),
        chunk(Bytes::from_static(&[3, 4]), SAMPLE_RATE),
    ]);
    let voice = synthesize_with(
        Some(&engine),
        "**Hello**",
        OGG.len(),
        SYNTHESIS_TIMEOUT,
        |pcm, rate, limit| async move {
            assert_eq!(pcm, [1, 2, 3, 4]);
            assert_eq!(rate, SAMPLE_RATE);
            assert_eq!(limit, OGG.len());
            Ok(OGG.to_vec())
        },
    )
    .await
    .expect("synthesis succeeds");
    assert_eq!(voice.as_deref(), Some(OGG));
    assert_eq!(*engine.requests.lock().unwrap(), ["Hello"]);
}

#[tokio::test]
async fn absent_engine_and_empty_text_never_encode() {
    assert!(
        synthesize_with(None, "hello", 16, SYNTHESIS_TIMEOUT, unexpected_encode)
            .await
            .expect("no provider is a text-only outcome")
            .is_none()
    );
    let engine = FixtureEngine::chunks(vec![]);
    assert!(
        synthesize_with(
            Some(&engine),
            "  ",
            16,
            SYNTHESIS_TIMEOUT,
            unexpected_encode,
        )
        .await
        .is_err()
    );
    assert!(engine.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_engine_streams_never_encode() {
    let pcm = || Bytes::from_static(&[1, 2]);
    for (case, chunks) in [
        ("empty stream", vec![]),
        ("zero rate", vec![chunk(pcm(), 0)]),
        (
            "changing rate",
            vec![chunk(pcm(), SAMPLE_RATE), chunk(pcm(), SAMPLE_RATE + 1)],
        ),
        ("upstream failure", vec![Err(EngineError::Upstream)]),
        (
            "over PCM limit",
            vec![chunk(vec![0; PCM_LIMIT + 2], SAMPLE_RATE)],
        ),
    ] {
        let engine = FixtureEngine::chunks(chunks);
        let outcome = synthesize_with(
            Some(&engine),
            "hello",
            16,
            SYNTHESIS_TIMEOUT,
            unexpected_encode,
        )
        .await;
        assert!(outcome.is_err(), "{case} must fail before encoding");
    }
}

#[tokio::test]
async fn exact_pcm_cap_is_allowed_and_non_ogg_or_oversize_is_rejected() {
    let engine = FixtureEngine::chunks(vec![
        chunk(vec![0; PCM_LIMIT - 2], SAMPLE_RATE),
        chunk(Bytes::from_static(&[1, 2]), SAMPLE_RATE),
    ]);
    let voice = synthesize_with(
        Some(&engine),
        "hello",
        OGG.len(),
        SYNTHESIS_TIMEOUT,
        |pcm, _, _| async move {
            assert_eq!(pcm.len(), PCM_LIMIT);
            assert_eq!(pcm[PCM_LIMIT - 2..], [1, 2]);
            Ok(OGG.to_vec())
        },
    )
    .await
    .expect("the exact PCM and Ogg caps are valid");
    assert_eq!(voice.as_deref(), Some(OGG));

    for bytes in [b"not ogg".as_slice(), b"OggSfixture!".as_slice()] {
        let engine = FixtureEngine::chunks(vec![chunk(Bytes::from_static(&[1, 2]), SAMPLE_RATE)]);
        let result = synthesize_with(
            Some(&engine),
            "hello",
            OGG.len(),
            SYNTHESIS_TIMEOUT,
            |_, _, _| async move { Ok(bytes.to_vec()) },
        )
        .await;
        assert!(result.is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_synthesis_times_out_and_drops_the_reply_stream() {
    let stream_owner = Arc::new(());
    let stream_lease = Arc::clone(&stream_owner);
    let stream = stream::pending()
        .map(move |chunk| {
            let _ = &stream_lease;
            chunk
        })
        .boxed();
    let engine = FixtureEngine::with_reply(stream);
    let started = tokio::time::Instant::now();
    let result = synthesize_with(
        Some(&engine),
        "hello",
        16,
        SYNTHESIS_TIMEOUT,
        unexpected_encode,
    )
    .await;
    assert!(result.is_err());
    assert_eq!(started.elapsed(), SYNTHESIS_TIMEOUT);
    assert_eq!(Arc::strong_count(&stream_owner), 1);
}

#[tokio::test]
async fn dropping_synthesis_releases_engine_stream_without_encoding() {
    let (started, observed_start) = tokio::sync::oneshot::channel();
    let stream_owner = Arc::new(());
    let stream_lease = Arc::clone(&stream_owner);
    let stream = stream::once(async move {
        let _lease = stream_lease;
        started.send(()).expect("caller observes the stream start");
        future::pending().await
    })
    .boxed();
    let engine = FixtureEngine::with_reply(stream);
    let mut synthesis = Box::pin(synthesize_with(
        Some(&engine),
        "hello",
        16,
        SYNTHESIS_TIMEOUT,
        unexpected_encode,
    ));
    tokio::select! {
        started = observed_start => started.expect("stream started"),
        result = &mut synthesis => panic!("synthesis settled before cancellation: {result:?}"),
    }
    drop(synthesis);
    assert_eq!(Arc::strong_count(&stream_owner), 1);
}

#[test]
fn ffmpeg_arguments_keep_python_opus_settings() {
    assert_eq!(
        ffmpeg_args(SAMPLE_RATE),
        [
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "s16le",
            "-ar",
            "24000",
            "-ac",
            "1",
            "-i",
            "pipe:0",
            "-c:a",
            "libopus",
            "-b:a",
            "32k",
            "-vbr",
            "on",
            "-application",
            "voip",
            "-f",
            "ogg",
            "pipe:1",
        ]
        .map(OsString::from)
    );
}

#[cfg(unix)]
mod subprocess {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Stdio;

    use super::*;

    const PIPE_INPUT: usize = 256 * 1024;
    const START_BUDGET: Duration = Duration::from_secs(5);

    fn fixture(directory: &Path, body: &str) -> ChildSpec<'static> {
        let executable = directory.join("encoder");
        fs::write(
            &executable,
            format!("#!/bin/sh\nprintf '%s\\n' \"$$\" > encoder.pid\n{body}\n"),
        )
        .expect("write controlled encoder");
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))
            .expect("make controlled encoder executable");
        ChildSpec::new(executable, directory.to_path_buf())
    }

    fn read_pid(directory: &Path) -> Option<u32> {
        fs::read_to_string(directory.join("encoder.pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    async fn started_pid(directory: &Path) -> u32 {
        tokio::time::timeout(START_BUDGET, async {
            loop {
                if let Some(pid) = read_pid(directory) {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("controlled encoder starts")
    }

    async fn assert_reaped(pid: u32) {
        tokio::time::timeout(START_BUDGET, async {
            loop {
                let status = tokio::process::Command::new("/bin/kill")
                    .arg("-0")
                    .arg(pid.to_string())
                    .stderr(Stdio::null())
                    .status()
                    .await
                    .expect("probe only the controlled encoder PID");
                if !status.success() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("encoder was terminated and reaped");
    }

    #[tokio::test]
    async fn encoder_drains_pipes_and_accepts_exact_output_cap() {
        let directory = tempfile::tempdir().unwrap();
        let spec = fixture(
            directory.path(),
            "i=0; while [ \"$i\" -lt 4096 ]; do printf '%s\\n' 'discarded encoder diagnostic' >&2; i=$((i+1)); done\n\
             printf 'OggSfixture'\nexec /bin/cat >/dev/null",
        );
        let result = encode_with(
            spec,
            OwnerLoss::Survive,
            vec![0; PIPE_INPUT],
            OGG.len(),
            SYNTHESIS_TIMEOUT,
        )
        .await
        .expect("concurrent pipes do not deadlock at the output cap");
        assert_eq!(result, OGG);
        assert_reaped(read_pid(directory.path()).expect("encoder PID")).await;
    }

    #[tokio::test]
    async fn one_byte_over_output_cap_stops_and_reaps_blocked_encoder() {
        let directory = tempfile::tempdir().unwrap();
        let spec = fixture(
            directory.path(),
            "printf 'OggSfixture!'\nexec /bin/sleep 30",
        );
        let result = tokio::time::timeout(
            START_BUDGET,
            encode_with(
                spec,
                OwnerLoss::Survive,
                vec![0; PIPE_INPUT],
                OGG.len(),
                SYNTHESIS_TIMEOUT,
            ),
        )
        .await
        .expect("overflow stops the child before the encode deadline");
        assert!(result.is_err());
        assert_reaped(read_pid(directory.path()).expect("encoder PID")).await;
    }

    #[tokio::test]
    async fn encode_timeout_and_future_drop_reap_blocked_encoder() {
        let timed_directory = tempfile::tempdir().unwrap();
        let spec = fixture(timed_directory.path(), "exec /bin/sleep 30");
        let result = encode_with(
            spec,
            OwnerLoss::Survive,
            vec![0; PIPE_INPUT],
            OGG.len(),
            Duration::from_secs(2),
        )
        .await;
        assert!(result.is_err());
        assert_reaped(read_pid(timed_directory.path()).expect("encoder PID")).await;

        let cancelled_directory = tempfile::tempdir().unwrap();
        let spec = fixture(cancelled_directory.path(), "exec /bin/sleep 30");
        let mut encoding = Box::pin(encode_with(
            spec,
            OwnerLoss::Survive,
            vec![0; PIPE_INPUT],
            OGG.len(),
            SYNTHESIS_TIMEOUT,
        ));
        let pid = tokio::select! {
            pid = started_pid(cancelled_directory.path()) => pid,
            result = &mut encoding => panic!("encoding finished before cancellation: {result:?}"),
        };
        drop(encoding);
        assert_reaped(pid).await;
    }

    #[tokio::test]
    async fn missing_and_failing_encoder_return_only_fixed_error() {
        let directory = tempfile::tempdir().unwrap();
        let missing = ChildSpec::new(directory.path().join("missing"), directory.path());
        let failed = fixture(directory.path(), "printf 'private diagnostic' >&2; exit 3");
        for spec in [missing, failed] {
            let error = encode_with(
                spec,
                OwnerLoss::Survive,
                vec![1, 2],
                OGG.len(),
                SYNTHESIS_TIMEOUT,
            )
            .await
            .expect_err("encoder unavailable or failed");
            assert_eq!(error.to_string(), "Telegram reply speech failed");
        }
    }
}
