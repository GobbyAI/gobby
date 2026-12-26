use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{StreamExt, stream};
use gobby_voice_wire::{Event, PROTOCOL_VERSION, write_event};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{advance, pause, resume, timeout};

use super::{CraneSettings, LocalSpeechPaths, PinnedArtifact, SpeechEngine, SpeechStream};

const BYTES: &[u8] = b"abc";
const DIGEST: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
const BOUND: Duration = Duration::from_secs(8);
const FIRST_MISSING: &str = "config.json";
const PINS: &[(PinnedArtifact, u64)] = &test_pins(3);
const SHORT_PIN: &[(PinnedArtifact, u64)] = &test_pins(2);
const LONG_PIN: &[(PinnedArtifact, u64)] = &test_pins(4);

pub(super) fn fixture_paths(executable: PathBuf, model_dir: PathBuf) -> LocalSpeechPaths {
    LocalSpeechPaths::from_pins(executable, model_dir, PINS)
}

fn private_folder(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn write_model(root: &Path, filename: &str, bytes: &[u8]) {
    let path = root.join(filename);
    private_folder(path.parent().unwrap());
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

pub(super) fn write_fixture_models(root: &Path) {
    for (pin, _) in PINS {
        write_model(root, pin.filename, BYTES);
    }
}

const fn test_pins(config_len: u64) -> [(PinnedArtifact, u64); 7] {
    [
        test_pin("model.safetensors", 3),
        test_pin(FIRST_MISSING, config_len),
        test_pin("merges.txt", 3),
        test_pin("speech_tokenizer/config.json", 3),
        test_pin("speech_tokenizer/model.safetensors", 3),
        test_pin("tokenizer_config.json", 3),
        test_pin("vocab.json", 3),
    ]
}

const fn test_pin(filename: &'static str, bytes: u64) -> (PinnedArtifact, u64) {
    (
        PinnedArtifact {
            repository: "fixture/tts",
            revision: "0123456789012345678901234567890123456789",
            filename,
            sha256: DIGEST,
        },
        bytes,
    )
}

type Body = stream::BoxStream<'static, io::Result<Bytes>>;

pub(super) struct DownloadRequest {
    filename: &'static str,
    response: oneshot::Sender<Body>,
}

#[derive(Clone)]
pub(super) enum DownloadSource {
    Stream(mpsc::UnboundedSender<DownloadRequest>),
    Loopback(reqwest::Url),
}

struct Fixture {
    dir: TempDir,
    paths: LocalSpeechPaths,
    requests: mpsc::UnboundedReceiver<DownloadRequest>,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let executable = dir.path().join("fixture-gvoice");
    let model_dir = dir.path().join("models");
    let mut script = String::from(
        "#!/bin/sh\ncd \"$(dirname \"$0\")\" || exit 1\nprintf 'start\\n' >> starts\n",
    );
    append_event(
        &mut script,
        Event::Ready {
            protocol: PROTOCOL_VERSION,
            sample_rate: 24_000,
        },
    )
    .await;
    for id in 1..=2_u64 {
        append_event(
            &mut script,
            Event::Pcm {
                id,
                samples: vec![1, 0],
            },
        )
        .await;
        append_event(&mut script, Event::Done { id }).await;
    }
    script.push_str("exec /bin/sleep 12\n");
    std::fs::write(&executable, script).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    private_folder(&model_dir);
    write_model(&model_dir, PINS[0].0.filename, BYTES);
    let mut paths = fixture_paths(executable, model_dir);
    let (requests_tx, requests) = mpsc::unbounded_channel();
    paths.test_download = Some(DownloadSource::Stream(requests_tx));
    Fixture {
        dir,
        paths,
        requests,
    }
}

async fn append_event(script: &mut String, event: Event) {
    let mut bytes = Vec::new();
    write_event(&mut bytes, &event).await.unwrap();
    script.push_str("printf '");
    for byte in bytes {
        write!(script, "\\{byte:03o}").unwrap();
    }
    script.push_str("'\n");
}

impl Fixture {
    fn engine(&self) -> Box<dyn SpeechEngine> {
        match self.paths.test_download.as_ref().unwrap() {
            DownloadSource::Stream(sender) => assert!(!sender.is_closed()),
            DownloadSource::Loopback(origin) => assert_eq!(origin.host_str(), Some("127.0.0.1")),
        }
        self.paths
            .select(
                "local",
                CraneSettings::new(
                    "http://127.0.0.1:1",
                    PathBuf::from("fixture.wav"),
                    "fixture transcript",
                ),
            )
            .expect("managed executable and primary fixture file select local speech")
    }

    fn spawned(&self) -> bool {
        self.dir.path().join("starts").exists()
    }

    async fn request(&mut self) -> DownloadRequest {
        timeout(BOUND, self.requests.recv())
            .await
            .expect("first use requests synthetic model assets")
            .expect("model worker kept its fetch source")
    }

    async fn supply_remaining(&mut self, first: DownloadRequest) {
        let mut pending: std::collections::BTreeSet<_> =
            PINS.iter().skip(1).map(|(pin, _)| pin.filename).collect();
        assert!(pending.remove(first.filename));
        send(first, stream::iter([Ok(Bytes::from_static(BYTES))]).boxed());
        while !pending.is_empty() {
            let request = self.request().await;
            assert!(pending.remove(request.filename), "each file fetches once");
            if pending.is_empty() {
                assert!(
                    !self.spawned(),
                    "the final file must verify before child start"
                );
            }
            send(
                request,
                stream::iter([Ok(Bytes::from_static(BYTES))]).boxed(),
            );
        }
    }
}

fn send(request: DownloadRequest, body: Body) {
    assert!(
        request.response.send(body).is_ok(),
        "fetch survives its original caller"
    );
}

async fn expect_pcm(mut speech: SpeechStream) {
    let chunk = timeout(BOUND, speech.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(chunk.pcm.as_ref(), &[1, 0]);
    assert!(timeout(BOUND, speech.next()).await.unwrap().is_none());
}

async fn expect_error(mut speech: SpeechStream) {
    assert!(matches!(
        timeout(BOUND, speech.next()).await.unwrap(),
        Some(Err(_))
    ));
    assert!(timeout(BOUND, speech.next()).await.unwrap().is_none());
}

#[tokio::test]
async fn warmup_never_fetches_and_first_synthesis_verifies_all_seven() {
    let mut fixture = fixture().await;
    let engine = fixture.engine();
    let ready = timeout(BOUND, engine.ready()).await.unwrap();
    let spawned = fixture.spawned();
    if spawned {
        timeout(BOUND, engine.unload()).await.unwrap();
    }
    assert!(
        ready.is_err(),
        "warmup cannot use a partially provisioned cache"
    );
    assert!(!spawned, "warmup cannot start a child with only one asset");
    assert!(fixture.requests.try_recv().is_err(), "warmup cannot fetch");

    let speech = engine.synthesize("first").await.unwrap();
    let first = fixture.request().await;
    fixture.supply_remaining(first).await;
    expect_pcm(speech).await;
    for (pin, _) in PINS {
        assert_eq!(
            std::fs::read(fixture.paths.model_dir.join(pin.filename)).unwrap(),
            BYTES
        );
    }
    timeout(BOUND, engine.unload()).await.unwrap();
}

#[tokio::test]
async fn concurrent_first_syntheses_share_the_model_fetch() {
    let mut fixture = fixture().await;
    let engine = fixture.engine();
    let first = engine.synthesize("first").await.unwrap();
    let request = fixture.request().await;
    let second = engine.synthesize("second").await.unwrap();
    fixture.supply_remaining(request).await;
    expect_pcm(first).await;
    expect_pcm(second).await;
    assert!(
        fixture.requests.try_recv().is_err(),
        "both replies share verified files"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.dir.path().join("starts")).unwrap(),
        "start\n"
    );
    timeout(BOUND, engine.unload()).await.unwrap();
}

#[tokio::test]
async fn model_fetch_survives_the_first_stream_being_dropped() {
    let mut fixture = fixture().await;
    let engine = fixture.engine();
    let first = engine.synthesize("first").await.unwrap();
    let request = fixture.request().await;
    drop(first);
    // Drive cancellation before admitting a replacement caller.
    tokio::task::yield_now().await;
    assert!(!fixture.spawned());
    fixture.supply_remaining(request).await;
    let second = engine.synthesize("second").await.unwrap();
    expect_pcm(second).await;
    assert!(
        fixture.requests.try_recv().is_err(),
        "replacement uses the original fetch"
    );
    timeout(BOUND, engine.unload()).await.unwrap();
}

async fn try_invalid_body(pins: &'static [(PinnedArtifact, u64)], body: Body) -> (bool, bool) {
    let mut fixture = fixture().await;
    fixture.paths.pins = pins;
    for (pin, _) in pins.iter().filter(|(pin, _)| pin.filename != FIRST_MISSING) {
        write_model(&fixture.paths.model_dir, pin.filename, BYTES);
    }
    let engine = fixture.engine();
    let speech = engine.synthesize("first").await.unwrap();
    let request = fixture.request().await;
    assert_eq!(request.filename, FIRST_MISSING);
    let invalid = fixture.paths.model_dir.join(request.filename);
    send(request, body);
    expect_error(speech).await;
    timeout(BOUND, engine.unload()).await.unwrap();
    (invalid.exists(), fixture.spawned())
}

#[tokio::test]
async fn wrong_digest_never_publishes_or_spawns() {
    let outcome =
        try_invalid_body(PINS, stream::iter([Ok(Bytes::from_static(b"abd"))]).boxed()).await;
    assert_eq!(outcome, (false, false), "no publish and no spawn");
}

#[tokio::test]
async fn overlong_body_never_publishes_or_spawns() {
    let outcome = try_invalid_body(
        SHORT_PIN,
        stream::iter([Ok(Bytes::from_static(BYTES))]).boxed(),
    )
    .await;
    assert_eq!(outcome, (false, false), "no publish and no spawn");
}

#[tokio::test]
async fn short_body_never_publishes_or_spawns() {
    let outcome = try_invalid_body(
        LONG_PIN,
        stream::iter([Ok(Bytes::from_static(BYTES))]).boxed(),
    )
    .await;
    assert_eq!(outcome, (false, false), "no publish and no spawn");
}

#[tokio::test]
async fn interrupted_body_never_publishes_or_spawns() {
    let outcome = try_invalid_body(
        PINS,
        stream::iter([
            Ok(Bytes::from_static(b"ab")),
            Err(io::Error::from(io::ErrorKind::ConnectionReset)),
        ])
        .boxed(),
    )
    .await;
    assert_eq!(outcome, (false, false), "no publish and no spawn");
}

#[tokio::test]
async fn foreign_redirect_never_requests_the_target_or_spawns() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut fixture = fixture().await;
    fixture.paths.test_download = Some(DownloadSource::Loopback(
        reqwest::Url::parse(&format!("http://{addr}/")).unwrap(),
    ));
    let (seen, mut requests) = mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            socket.read_line(&mut request).await.unwrap();
            let trap = request.starts_with("GET /trap ");
            seen.send(trap).unwrap();
            let response = if trap {
                "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc".to_owned()
            } else {
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://localhost:{}/trap\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    addr.port()
                )
            };
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let engine = fixture.engine();
    let speech = engine.synthesize("first").await.unwrap();
    let first_request = timeout(BOUND, requests.recv()).await;
    let outcome = if first_request.is_ok() {
        let mut speech = speech;
        timeout(BOUND, speech.next()).await.ok().flatten()
    } else {
        drop(speech);
        None
    };
    timeout(BOUND, engine.unload()).await.unwrap();
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    assert_eq!(
        first_request.expect("first synthesis contacts the loopback origin"),
        Some(false)
    );
    assert!(matches!(outcome, Some(Err(_))));
    assert!(
        requests.try_recv().is_err(),
        "transport must reject the foreign destination before requesting it"
    );
    assert!(!fixture.spawned());
}

#[tokio::test]
async fn failed_fetch_retries_only_after_its_cooldown() {
    let mut fixture = fixture().await;
    let engine = fixture.engine();
    let first = engine.synthesize("first").await.unwrap();
    send(
        fixture.request().await,
        stream::iter([Err(io::Error::from(io::ErrorKind::ConnectionReset))]).boxed(),
    );
    expect_error(first).await;

    let early = engine.synthesize("early retry").await.unwrap();
    expect_error(early).await;
    assert!(
        fixture.requests.try_recv().is_err(),
        "cooldown suppresses another fetch"
    );
    assert!(!fixture.spawned());

    pause();
    advance(Duration::from_secs(60)).await;
    resume();
    let later = engine.synthesize("later retry").await.unwrap();
    let request = fixture.request().await;
    fixture.supply_remaining(request).await;
    expect_pcm(later).await;
    timeout(BOUND, engine.unload()).await.unwrap();
}
