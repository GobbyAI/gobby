//! Crane transport contract against a scripted loopback server.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::future::pending;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{Method, Request, Response, StatusCode};
use base64::Engine;
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use gobby_voice::crane::{CraneEngine, CraneLimits, CraneSettings};
use gobby_voice::engine::{EngineError, SpeechEngine, SpeechStream, select_speech_engine};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);
const WAV: &[u8] = b"RIFF\x2a\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\xc0\x5d\x00\x00\x80\xbb\x00\x00\x02\x00\x10\x00data\x06\x00\x00\x00\x01\x00\x02\x00\x03\x00";
const TRANSCRIPT: &str = "Reference transcript.";
const PCM: &[u8] = b"\x01\x00\x02\x00\x03\x00";

struct Reference {
    home: TempDir,
    path: PathBuf,
}

impl Reference {
    fn new() -> Self {
        let home = tempfile::tempdir().expect("reference tempdir");
        let path = home.path().join("reference.wav");
        std::fs::write(&path, WAV).expect("reference WAV");
        Self { home, path }
    }

    fn settings(&self, server: &Server) -> CraneSettings {
        CraneSettings::new(&server.url, &self.path, format!(" {TRANSCRIPT}\n"))
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.home.path().join(name);
        std::fs::write(&path, bytes).expect("reference fixture");
        path
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Seen {
    method: Method,
    path: String,
    body: Bytes,
}

enum Payload {
    Chunks(Vec<Bytes>),
    Gated {
        first: Bytes,
        remainder: Bytes,
        first_sent: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    },
    Live {
        id: usize,
        first: Bytes,
    },
    PendingHeaders,
}

struct Reply {
    status: StatusCode,
    headers: Vec<(&'static str, &'static str)>,
    payload: Payload,
}

impl Reply {
    fn status(status: StatusCode) -> Self {
        Self {
            status,
            headers: Vec::new(),
            payload: Payload::Chunks(Vec::new()),
        }
    }

    fn pcm(chunks: &[&'static [u8]]) -> Self {
        Self {
            status: StatusCode::OK,
            headers: vec![
                ("content-type", "audio/pcm"),
                ("x-audio-channels", "1"),
                ("x-audio-format", "s16le"),
                ("x-sample-rate", "24000"),
            ],
            payload: Payload::Chunks(chunks.iter().copied().map(Bytes::from_static).collect()),
        }
    }

    fn header(mut self, name: &'static str, value: Option<&'static str>) -> Self {
        self.headers.retain(|(key, _)| *key != name);
        if let Some(value) = value {
            self.headers.push((name, value));
        }
        self
    }

    fn live(id: usize, first: Bytes) -> Self {
        Self {
            payload: Payload::Live { id, first },
            ..Self::pcm(&[])
        }
    }

    fn pending_headers() -> Self {
        Self {
            payload: Payload::PendingHeaders,
            ..Self::status(StatusCode::OK)
        }
    }
}

// The server's response stays live until the client releases its HTTP body.
// Drop is observable independently of the client's next stream poll.
struct LiveBody {
    id: usize,
    first: Option<Bytes>,
    closed: UnboundedSender<usize>,
}

impl Stream for LiveBody {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.first.take() {
            Some(bytes) => Poll::Ready(Some(Ok(bytes))),
            None => Poll::Pending,
        }
    }
}

impl Drop for LiveBody {
    fn drop(&mut self) {
        let _ = self.closed.send(self.id);
    }
}

#[derive(Clone)]
struct Script {
    replies: Arc<Mutex<VecDeque<Reply>>>,
    seen: UnboundedSender<Seen>,
    closed: UnboundedSender<usize>,
}

async fn respond(State(script): State<Script>, request: Request<Body>) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let body = to_bytes(body, 128 * 1024)
        .await
        .expect("fixture request body");
    script
        .seen
        .send(Seen {
            method: parts.method,
            path: parts.uri.to_string(),
            body,
        })
        .expect("capture fixture request");
    let reply = script
        .replies
        .lock()
        .expect("script")
        .pop_front()
        .unwrap_or_else(|| Reply::status(StatusCode::INTERNAL_SERVER_ERROR));
    let body = match reply.payload {
        Payload::Chunks(chunks) => {
            Body::from_stream(stream::iter(chunks.into_iter().map(Ok::<_, Infallible>)))
        }
        Payload::Gated {
            first,
            remainder,
            first_sent,
            release,
        } => Body::from_stream(
            stream::once(async move { Ok::<_, Infallible>(first) }).chain(stream::once(
                async move {
                    first_sent.send(()).expect("first fragment observed");
                    release.await.expect("release remainder");
                    Ok::<_, Infallible>(remainder)
                },
            )),
        ),
        Payload::Live { id, first } => Body::from_stream(LiveBody {
            id,
            first: Some(first),
            closed: script.closed,
        }),
        Payload::PendingHeaders => pending().await,
    };
    let mut response = Response::builder().status(reply.status);
    for (name, value) in reply.headers {
        response = response.header(name, value);
    }
    response.body(body).expect("fixture response")
}

struct Server {
    url: String,
    seen: UnboundedReceiver<Seen>,
    closed: UnboundedReceiver<usize>,
    task: JoinHandle<()>,
}

impl Server {
    async fn new(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback bind");
        let url = format!(
            "http://{}",
            listener.local_addr().expect("loopback address")
        );
        let (seen_tx, seen) = unbounded_channel();
        let (closed_tx, closed) = unbounded_channel();
        let app = Router::new().fallback(respond).with_state(Script {
            replies: Arc::new(Mutex::new(replies.into())),
            seen: seen_tx,
            closed: closed_tx,
        });
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("loopback server");
        });
        Self {
            url,
            seen,
            closed,
            task,
        }
    }

    fn request(&mut self, method: Method, path: &str) -> Seen {
        let got = self.seen.try_recv().expect("request reached loopback fake");
        assert_eq!(got.method, method);
        assert_eq!(got.path, path);
        got
    }

    fn no_request(&mut self) {
        assert_eq!(self.seen.try_recv(), Err(TryRecvError::Empty));
    }

    async fn closed(&mut self, id: usize) {
        assert_eq!(
            timeout(WAIT, self.closed.recv())
                .await
                .expect("HTTP body released"),
            Some(id)
        );
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn speech_error(result: Result<SpeechStream, EngineError>) -> Option<EngineError> {
    match result {
        Err(error) => Some(error),
        Ok(mut chunks) => timeout(WAIT, async {
            while let Some(chunk) = chunks.next().await {
                if let Err(error) = chunk {
                    return Some(error);
                }
            }
            None
        })
        .await
        .expect("speech stream terminates"),
    }
}

fn expected_request(text: &str) -> Value {
    json!({
        "model": "Qwen3-TTS-12Hz-0.6B-Base",
        "input": text,
        "reference_audio": format!("data:audio/wav;base64,{}", base64::engine::general_purpose::STANDARD.encode(WAV)),
        "reference_text": TRANSCRIPT,
        "stream": true,
        "response_format": "pcm",
    })
}

#[tokio::test]
async fn reference_and_readiness_are_checked() {
    let mut server = Server::new(vec![
        Reply::status(StatusCode::TEMPORARY_REDIRECT).header("location", Some("/redirect-target")),
        Reply::status(StatusCode::SERVICE_UNAVAILABLE),
        Reply::status(StatusCode::OK),
    ])
    .await;
    let reference = Reference::new();
    let settings = reference.settings(&server);
    for (path, text) in [
        (reference.home.path().join("missing.wav"), TRANSCRIPT),
        (reference.write("empty.wav", &[]), TRANSCRIPT),
        (
            reference.write("truncated.wav", &WAV[..WAV.len() - 1]),
            TRANSCRIPT,
        ),
        (reference.path.clone(), " \t\n"),
    ] {
        let engine = CraneEngine::new(CraneSettings {
            reference_audio: path,
            reference_text: text.into(),
            ..settings.clone()
        });
        assert_eq!(engine.ready().await, Err(EngineError::InvalidReference));
        assert_eq!(
            speech_error(engine.synthesize("Hello.").await).await,
            Some(EngineError::InvalidReference)
        );
        server.no_request();
    }
    let engine = CraneEngine::new(settings);
    assert_eq!(engine.ready().await, Err(EngineError::Upstream));
    server.request(Method::GET, "/ready");
    assert_eq!(engine.ready().await, Err(EngineError::Upstream));
    server.request(Method::GET, "/ready");
    assert_eq!(engine.ready().await, Ok(()));
    server.request(Method::GET, "/ready");
    server.no_request();
}

#[tokio::test]
async fn streams_pcm_and_refuses_invalid_headers() {
    let mut server = Server::new(vec![
        Reply::pcm(&[b"\x01", b"\x00\x02", b"\x00", b"\x03\x00"])
            .header("x-sample-rate", Some("16000"))
            .header("content-type", Some("audio/pcm; codecs=x")),
        Reply::pcm(&[PCM]).header("content-type", Some("application/json")),
    ])
    .await;
    let reference = Reference::new();
    let engine = CraneEngine::new(reference.settings(&server));
    let result = engine.synthesize("Hello.").await;
    assert!(
        result.is_ok(),
        "speech should start, got {:?}",
        result.as_ref().err()
    );
    let mut stream = result.expect("speech stream");
    let mut joined = Vec::new();
    while let Some(chunk) = timeout(WAIT, stream.next()).await.expect("speech chunk") {
        let chunk = chunk.expect("valid PCM chunk");
        assert_eq!(chunk.sample_rate, 16000);
        assert!(!chunk.pcm.is_empty() && chunk.pcm.len() % 2 == 0);
        joined.extend_from_slice(&chunk.pcm);
    }
    assert_eq!(joined.as_slice(), PCM);
    let got = server.request(Method::POST, "/v1/audio/speech");
    assert_eq!(
        serde_json::from_slice::<Value>(&got.body).expect("speech JSON"),
        expected_request("Hello.")
    );
    assert_eq!(
        speech_error(engine.synthesize("Hello.").await).await,
        Some(EngineError::InvalidStream)
    );
    server.request(Method::POST, "/v1/audio/speech");
    server.no_request();
}

#[tokio::test]
async fn startup_buffers_until_half_a_second_of_pcm() {
    let first = Bytes::from([1, 0].repeat(1000));
    let remainder = Bytes::from([2, 0].repeat(11000));
    let expected = [first.as_ref(), remainder.as_ref()].concat();
    let (sent, received) = oneshot::channel();
    let (release, gate) = oneshot::channel();
    let mut server = Server::new(vec![Reply {
        payload: Payload::Gated {
            first,
            remainder,
            first_sent: sent,
            release: gate,
        },
        ..Reply::pcm(&[])
    }])
    .await;
    let reference = Reference::new();
    let engine = CraneEngine::new(reference.settings(&server));
    let result = engine.synthesize("Hello.").await;
    assert!(
        result.is_ok(),
        "speech should start, got {:?}",
        result.as_ref().err()
    );
    let mut stream = result.expect("speech stream");
    let chunk = {
        let next = stream.next();
        tokio::pin!(next);
        tokio::select! {
            biased;
            _ = &mut next => panic!("speech yielded before the remainder was released"),
            ready = timeout(WAIT, received) => ready.expect("fixture first fragment sent").expect("fixture sender"),
        }
        release.send(()).expect("fixture remainder gate");
        timeout(WAIT, next)
            .await
            .expect("first chunk")
            .expect("first speech")
            .expect("PCM")
    };
    assert_eq!(chunk.sample_rate, 24000);
    assert_eq!(chunk.pcm.len(), 24000);
    assert_eq!(chunk.pcm.as_ref(), expected.as_slice());
    assert!(
        timeout(WAIT, stream.next())
            .await
            .expect("end of speech")
            .is_none()
    );
    server.request(Method::POST, "/v1/audio/speech");
    server.no_request();
}

#[tokio::test]
async fn invalid_pcm_frames_and_headers_are_rejected() {
    let replies = vec![
        Reply::pcm(&[b"\x01\x00\x02"]),
        Reply::pcm(&[]),
        Reply::pcm(&[PCM]).header("x-audio-channels", Some("2")),
        Reply::pcm(&[PCM]).header("x-audio-format", Some("s16be")),
        Reply::pcm(&[PCM]).header("x-sample-rate", None),
        Reply::pcm(&[PCM]).header("x-sample-rate", Some("")),
        Reply::pcm(&[PCM]).header("x-sample-rate", Some("7999")),
        Reply::pcm(&[PCM]).header("x-sample-rate", Some("192001")),
        Reply::pcm(&[PCM]).header("x-sample-rate", Some("24000.0")),
        Reply::pcm(&[PCM]).header("x-sample-rate", Some("+16000")),
        Reply::pcm(&[PCM]).header("x-sample-rate", Some("١٦٠٠٠")),
    ];
    let count = replies.len();
    let mut server = Server::new(replies).await;
    let reference = Reference::new();
    let engine = CraneEngine::new(reference.settings(&server));
    for _ in 0..count {
        assert_eq!(
            speech_error(engine.synthesize("Hello.").await).await,
            Some(EngineError::InvalidStream)
        );
        server.request(Method::POST, "/v1/audio/speech");
    }
    server.no_request();
}

#[tokio::test]
async fn redirect_status_and_timeout_are_upstream() {
    let replies = [
        Reply::status(StatusCode::TEMPORARY_REDIRECT).header("location", Some("/redirect-target")),
        Reply::status(StatusCode::SERVICE_UNAVAILABLE),
        Reply::pending_headers(),
    ];
    let reference = Reference::new();
    for reply in replies {
        let mut server = Server::new(vec![reply]).await;
        let mut settings = reference.settings(&server);
        settings.io_timeout = Duration::from_secs(1);
        let engine = CraneEngine::new(settings);
        let result = timeout(WAIT, engine.synthesize("Hello."))
            .await
            .expect("request deadline");
        assert_eq!(speech_error(result).await, Some(EngineError::Upstream));
        server.request(Method::POST, "/v1/audio/speech");
        server.no_request();
    }
}

#[tokio::test]
async fn blank_text_skips_reference_and_network() {
    let mut server = Server::new(Vec::new()).await;
    let reference = Reference::new();
    let engine = CraneEngine::new(CraneSettings {
        reference_audio: reference.home.path().join("missing.wav"),
        ..reference.settings(&server)
    });
    let result = engine.synthesize(" \t\n").await;
    assert!(result.is_ok(), "blank speech is empty, not an error");
    let mut stream = result.expect("empty stream");
    assert!(
        timeout(WAIT, stream.next())
            .await
            .expect("empty stream terminates")
            .is_none()
    );
    server.no_request();
}

#[tokio::test]
async fn dropping_one_stream_and_unload_release_live_bodies() {
    let first_pcm = Bytes::from([1, 0].repeat(12000));
    let second_pcm = Bytes::from([2, 0].repeat(12000));
    let mut server = Server::new(vec![
        Reply::live(1, first_pcm.clone()),
        Reply::live(2, second_pcm.clone()),
        Reply::pcm(&[PCM]),
    ])
    .await;
    let reference = Reference::new();
    let engine = CraneEngine::new(reference.settings(&server));
    let result = engine.synthesize("First.").await;
    assert!(result.is_ok(), "first speech must start");
    let mut first = result.expect("first stream");
    let chunk = timeout(WAIT, first.next())
        .await
        .expect("first fragment")
        .expect("first chunk")
        .expect("PCM");
    assert_eq!(chunk.pcm, first_pcm);
    let mut second = engine.synthesize("Second.").await.expect("second stream");
    let chunk = timeout(WAIT, second.next())
        .await
        .expect("second fragment")
        .expect("second chunk")
        .expect("PCM");
    assert_eq!(chunk.pcm, second_pcm);
    server.request(Method::POST, "/v1/audio/speech");
    server.request(Method::POST, "/v1/audio/speech");

    drop(first);
    server.closed(1).await;
    assert_eq!(
        server.closed.try_recv(),
        Err(TryRecvError::Empty),
        "second stream remains live"
    );
    timeout(WAIT, engine.unload()).await.expect("engine unload");
    server.closed(2).await;
    drop(second);

    let mut next = engine
        .synthesize("Next.")
        .await
        .expect("speech after unload");
    let chunk = timeout(WAIT, next.next())
        .await
        .expect("next fragment")
        .expect("next chunk")
        .expect("PCM");
    assert_eq!(chunk.pcm.as_ref(), PCM);
    assert!(
        timeout(WAIT, next.next())
            .await
            .expect("end of speech")
            .is_none()
    );
    server.request(Method::POST, "/v1/audio/speech");
    server.no_request();
}

#[tokio::test]
async fn crane_provider_selects_engine() {
    let mut server = Server::new(vec![Reply::status(StatusCode::OK)]).await;
    let reference = Reference::new();
    let settings = reference.settings(&server);
    let selected = select_speech_engine("crane", settings);
    assert!(selected.is_ok(), "crane is the registered provider");
    let engine = selected.expect("Crane engine");
    assert_eq!(engine.ready().await, Ok(()));
    server.request(Method::GET, "/ready");
    server.no_request();
}

#[test]
fn unregistered_providers_are_unknown() {
    let settings = CraneSettings::new("http://127.0.0.1:1", Path::new("unused.wav"), TRANSCRIPT);
    for name in ["chatterbox", "other", "", "Crane"] {
        assert_eq!(
            select_speech_engine(name, settings.clone()).err(),
            Some(EngineError::UnknownProvider)
        );
    }
}

#[test]
fn unprovisioned_local_speech_is_unavailable() {
    let settings = CraneSettings::new("http://127.0.0.1:1", Path::new("unused.wav"), TRANSCRIPT);
    let error = select_speech_engine("local", settings)
        .err()
        .expect("no local engine has been provisioned");
    assert_eq!(error.to_string(), "Local speech engine is not provisioned");
}

const DEFAULT_REFERENCE_BYTES: usize = 16 * 1024 * 1024;

#[test]
fn crane_catalog_defaults_are_registered() {
    use gobby_core::config::exact_key_default;

    assert_eq!(
        exact_key_default("voice.tts_crane_reference_max_bytes").and_then(Value::as_u64),
        Some(16_777_216)
    );
    assert_eq!(
        exact_key_default("voice.tts_crane_reply_queue_capacity").and_then(Value::as_u64),
        Some(1)
    );
}

#[test]
fn crane_limits_refuse_zero() {
    assert!(CraneLimits::new(0, 1).is_none());
    assert!(CraneLimits::new(DEFAULT_REFERENCE_BYTES, 0).is_none());
}

fn sized_reference(reference: &Reference, name: &str, len: usize) -> PathBuf {
    use std::io::Write;

    const HEADER_BYTES: usize = 44;
    let path = reference.home.path().join(name);
    let mut header = WAV[..HEADER_BYTES].to_vec();
    let riff_size = u32::try_from(len - 8).expect("fixture RIFF length");
    let data_size = u32::try_from(len - HEADER_BYTES).expect("fixture data length");
    header[4..8].copy_from_slice(&riff_size.to_le_bytes());
    header[40..44].copy_from_slice(&data_size.to_le_bytes());
    let mut file = std::fs::File::create(&path).expect("create reference WAV");
    file.write_all(&header).expect("reference WAV header");
    file.set_len(u64::try_from(len).expect("fixture length"))
        .expect("reference PCM samples");
    path
}

#[tokio::test]
async fn reference_above_default_limit_is_refused_without_a_request() {
    let mut server = Server::new(vec![Reply::status(StatusCode::OK)]).await;
    let reference = Reference::new();
    let engine = CraneEngine::new(CraneSettings {
        reference_audio: sized_reference(&reference, "over.wav", DEFAULT_REFERENCE_BYTES + 2),
        ..reference.settings(&server)
    });

    assert_eq!(engine.ready().await, Err(EngineError::InvalidReference));
    server.no_request();
}

#[tokio::test]
async fn reference_at_default_limit_is_accepted() {
    let mut server = Server::new(vec![Reply::status(StatusCode::OK)]).await;
    let reference = Reference::new();
    let engine = CraneEngine::new(CraneSettings {
        reference_audio: sized_reference(&reference, "at.wav", DEFAULT_REFERENCE_BYTES),
        ..reference.settings(&server)
    });

    assert_eq!(engine.ready().await, Ok(()));
    server.request(Method::GET, "/ready");
    server.no_request();
}

#[tokio::test]
async fn reference_above_overridden_limit_is_refused_without_a_request() {
    let mut server = Server::new(vec![Reply::status(StatusCode::OK)]).await;
    let reference = Reference::new();
    let limits = CraneLimits::new(WAV.len() - 1, 1).expect("positive fixture limits");
    let engine = CraneEngine::with_limits(reference.settings(&server), limits);

    assert_eq!(engine.ready().await, Err(EngineError::InvalidReference));
    server.no_request();
}

#[tokio::test]
async fn directory_reference_is_refused_without_a_request() {
    let mut server = Server::new(Vec::new()).await;
    let reference = Reference::new();
    let engine = CraneEngine::new(CraneSettings {
        reference_audio: reference.home.path().to_path_buf(),
        ..reference.settings(&server)
    });

    assert_eq!(engine.ready().await, Err(EngineError::InvalidReference));
    server.no_request();
}

#[cfg(unix)]
#[tokio::test]
async fn fifo_reference_is_refused_without_opening_it() {
    use std::process::Command;

    let mut server = Server::new(Vec::new()).await;
    let reference = Reference::new();
    let path = reference.home.path().join("fifo.wav");
    assert!(
        Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("create FIFO")
            .success()
    );
    let engine = CraneEngine::new(CraneSettings {
        reference_audio: path.clone(),
        ..reference.settings(&server)
    });

    // No writer exists during observation, so opening the FIFO for reading would block.
    let observed = timeout(WAIT, engine.ready()).await;
    if observed.is_err() {
        // Release the old blocking reader after recording the timeout so the runtime can exit.
        let mut writer = tokio::process::Command::new("sh")
            .arg("-c")
            .arg("exec 3>\"$1\"")
            .arg("crane-fifo-fixture")
            .arg(&path)
            .kill_on_drop(true)
            .spawn()
            .expect("start FIFO cleanup writer");
        if !matches!(timeout(WAIT, writer.wait()).await, Ok(Ok(_))) {
            let _ = writer.kill().await;
        }
    }

    assert!(
        matches!(observed, Ok(Err(EngineError::InvalidReference))),
        "FIFO must be refused before opening it, got {observed:?}"
    );
    server.no_request();
}
