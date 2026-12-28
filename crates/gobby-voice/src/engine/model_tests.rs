use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::{body::Body as HttpBody, extract::State, http::Request};
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
use gobby_voice_wire::{Event, PROTOCOL_VERSION, write_event};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{advance, pause, resume, sleep, timeout};

use super::{
    CraneSettings, EngineError, LocalSpeechPaths, PinnedArtifact, SpeechEngine, SpeechRuntime,
    SpeechSettings, SpeechStatus, SpeechStream,
};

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

pub(super) fn private_folder(path: &Path) {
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

impl DownloadSource {
    pub(super) async fn body(
        &self,
        clients: &crate::stt::artifact_client::ArtifactClients,
        pin: &PinnedArtifact,
    ) -> io::Result<Body> {
        match self {
            Self::Stream(requests) => {
                let (response, body) = oneshot::channel();
                requests
                    .send(DownloadRequest {
                        filename: pin.filename,
                        response,
                    })
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
                body.await.map_err(|_| io::ErrorKind::BrokenPipe.into())
            }
            Self::Loopback(origin) => Ok(crate::stt::artifact_resolver::body_chunks(
                clients.fetch_loopback_speech(origin, pin).await?,
            )
            .boxed()),
        }
    }
}

struct Fixture {
    dir: TempDir,
    paths: LocalSpeechPaths,
    requests: mpsc::UnboundedReceiver<DownloadRequest>,
}

struct RunningSpeech {
    runtime: Arc<SpeechRuntime>,
    epoch: ConfigEpoch,
    config: watch::Sender<ConfigEpoch>,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl RunningSpeech {
    fn new(paths: LocalSpeechPaths, transcript: &str, stt_enabled: bool) -> Self {
        let epoch = ConfigEpoch {
            revision: 1,
            active_values: Arc::new(
                serde_json::from_value(json!({
                    "voice.enabled": true,
                    "voice.tts_enabled": true,
                    "voice.tts_provider": "local",
                    "voice.tts_reference_audio": "fixture.wav",
                    "voice.tts_reference_text": transcript,
                    "voice.stt_enabled": stt_enabled,
                }))
                .unwrap(),
            ),
        };
        let (config, receiver) = watch::channel(epoch.clone());
        let (shutdown, stop) = oneshot::channel();
        let runtime = Arc::new(SpeechRuntime::new(paths));
        let task = tokio::spawn({
            let runtime = Arc::clone(&runtime);
            async move { runtime.run(receiver, stop).await }
        });
        Self {
            runtime,
            epoch,
            config,
            shutdown,
            task,
        }
    }

    fn settings(&self) -> SpeechSettings {
        SpeechSettings::read(&self.epoch.active_values, true, true)
    }

    async fn wait_status(&self, matches: impl Fn(&SpeechStatus) -> bool) -> SpeechStatus {
        timeout(BOUND, async {
            loop {
                if let Some(status) = self.runtime.status(&self.settings())
                    && matches(&status)
                {
                    return status;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("speech runtime publishes the expected readiness status")
    }

    fn engine(&self) -> Arc<dyn SpeechEngine> {
        self.runtime
            .engine(&self.epoch)
            .expect("the configured runtime exposes an engine before files are fetched")
    }

    async fn stop(self) {
        self.shutdown.send(()).unwrap();
        timeout(BOUND, self.task).await.unwrap().unwrap();
    }
}

struct RefusingPublisher;

impl FramePublisher for RefusingPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Err(PublishRefused)
    }
}

async fn status_route(running: &RunningSpeech) -> Value {
    let (config_publisher, config) = config_channel(running.epoch.clone());
    let mut extensions = Extensions::new();
    extensions.insert_shared(Arc::clone(&running.runtime));
    let context = Arc::new(FamilyContext::new(ContextParts {
        publisher: Arc::new(RefusingPublisher),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions,
    }));
    let request = Request::builder()
        .uri("/api/voice/status")
        .body(HttpBody::empty())
        .unwrap();
    let response = crate::http::status(State(context), request).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 32 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn settled_warmup(running: &RunningSpeech) -> SpeechStatus {
    running
        .wait_status(|status| !matches!(status, SpeechStatus::Warming))
        .await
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
            .expect("managed executable and valid reference select local speech before asset acquisition")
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
        let mut pending: std::collections::BTreeSet<_> = PINS
            .iter()
            .map(|(pin, _)| pin.filename)
            .filter(|filename| !self.paths.model_dir.join(filename).exists())
            .collect();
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
async fn local_first_synthesis_selects_and_fills_an_empty_cache() {
    let mut fixture = fixture().await;
    std::fs::remove_file(fixture.paths.model_dir.join(PINS[0].0.filename)).unwrap();
    let running = RunningSpeech::new(fixture.paths.clone(), "fixture transcript", false);
    let warmup = settled_warmup(&running).await;
    assert!(!matches!(warmup, SpeechStatus::Ready));
    assert!(fixture.requests.try_recv().is_err(), "warmup cannot fetch");
    let engine = running.engine();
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
    running.stop().await;
}

#[tokio::test]
async fn warmup_retries_preserve_the_first_synthesis_and_its_fetch() {
    let mut fixture = fixture().await;
    std::fs::remove_file(fixture.paths.model_dir.join(PINS[0].0.filename)).unwrap();
    let running = RunningSpeech::new(fixture.paths.clone(), "fixture transcript", false);
    assert!(!matches!(
        settled_warmup(&running).await,
        SpeechStatus::Ready
    ));
    let engine = running.engine();
    let speech = engine.synthesize("first").await.unwrap();
    let first = fixture.request().await;

    for (retry, delay) in [61, 121].into_iter().enumerate() {
        pause();
        advance(Duration::from_secs(delay)).await;
        resume();
        assert!(!matches!(
            running
                .wait_status(|_| {
                    running
                        .runtime
                        .completed_warmups
                        .load(std::sync::atomic::Ordering::Relaxed)
                        == retry + 2
                })
                .await,
            SpeechStatus::Ready
        ));
        assert!(
            Arc::ptr_eq(&engine, &running.engine()),
            "retry keeps the current engine"
        );
        assert!(!fixture.spawned());
        assert!(
            fixture.requests.try_recv().is_err(),
            "retry cannot start a second fetch"
        );
    }

    fixture.supply_remaining(first).await;
    expect_pcm(speech).await;
    assert!(matches!(
        running
            .wait_status(|status| matches!(status, SpeechStatus::Ready))
            .await,
        SpeechStatus::Ready
    ));
    assert!(fixture.requests.try_recv().is_err());
    running.stop().await;
}

async fn start_partial_download(
    fixture: &mut Fixture,
    running: &RunningSpeech,
) -> (SpeechStream, PathBuf, oneshot::Receiver<()>) {
    let speech = running.engine().synthesize("first").await.unwrap();
    let request = fixture.request().await;
    let destination = fixture.paths.model_dir.join(request.filename);
    let (body_polled, polled) = oneshot::channel();
    let (body_alive, alive) = oneshot::channel();
    let first_chunk = stream::once(async { Ok(Bytes::from_static(b"ab")) });
    let unfinished = stream::once(async {
        let _body_alive = body_alive;
        body_polled.send(()).unwrap();
        std::future::pending::<io::Result<Bytes>>().await
    });
    send(request, first_chunk.chain(unfinished).boxed());
    timeout(BOUND, polled).await.unwrap().unwrap();
    (speech, destination, alive)
}

async fn assert_partial_download_discarded(
    mut speech: SpeechStream,
    destination: PathBuf,
    alive: oneshot::Receiver<()>,
) -> bool {
    timeout(BOUND, alive)
        .await
        .expect("generation cleanup drops the model response body")
        .expect_err("the synthetic response body never completes");
    let terminal = timeout(BOUND, speech.next()).await.unwrap();
    if matches!(terminal, Some(Err(_))) {
        assert!(timeout(BOUND, speech.next()).await.unwrap().is_none());
    } else {
        assert!(terminal.is_none(), "cancelled generation cannot emit PCM");
    }
    !destination.exists()
}

fn remaining_model_files(directory: &Path) -> Vec<PathBuf> {
    let mut remaining = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        let path = entry.path();
        if kind.is_dir() {
            remaining.extend(remaining_model_files(&path));
        } else if !kind.is_file() || path.extension().is_none_or(|extension| extension != "lock") {
            remaining.push(path);
        }
    }
    remaining
}

#[tokio::test]
async fn shutting_down_during_first_download_discards_partial_model() {
    let mut fixture = fixture().await;
    std::fs::remove_file(fixture.paths.model_dir.join(PINS[0].0.filename)).unwrap();
    let running = RunningSpeech::new(fixture.paths.clone(), "fixture transcript", false);
    settled_warmup(&running).await;
    let (speech, destination, alive) = start_partial_download(&mut fixture, &running).await;
    running.stop().await;
    assert!(assert_partial_download_discarded(speech, destination, alive).await);
    assert_eq!(
        remaining_model_files(&fixture.paths.model_dir),
        Vec::<PathBuf>::new()
    );
    assert!(!fixture.spawned());
}

#[tokio::test]
async fn changing_settings_during_first_download_discards_partial_model() {
    let mut fixture = fixture().await;
    std::fs::remove_file(fixture.paths.model_dir.join(PINS[0].0.filename)).unwrap();
    let running = RunningSpeech::new(fixture.paths.clone(), "fixture transcript", false);
    settled_warmup(&running).await;
    let (speech, destination, alive) = start_partial_download(&mut fixture, &running).await;
    let mut next = running.epoch.clone();
    next.revision += 1;
    Arc::make_mut(&mut next.active_values).insert("voice.enabled".into(), json!(false));
    running.config.send(next).unwrap();
    assert!(assert_partial_download_discarded(speech, destination, alive).await);
    assert_eq!(
        remaining_model_files(&fixture.paths.model_dir),
        Vec::<PathBuf>::new()
    );
    assert!(!fixture.spawned());
    running.stop().await;
}

#[tokio::test]
async fn voice_status_advertises_downloadable_local_speech_before_warmup() {
    let mut fixture = fixture().await;
    std::fs::remove_file(fixture.paths.model_dir.join(PINS[0].0.filename)).unwrap();
    for stt_enabled in [false, true] {
        let running = RunningSpeech::new(fixture.paths.clone(), "fixture transcript", stt_enabled);
        settled_warmup(&running).await;
        let body = status_route(&running).await;
        running.stop().await;
        assert_eq!(body["tts_available"], true);
        assert_eq!(body["tts_reason"], "");
        assert_eq!(body["tts_warmup_status"], "idle");
        assert_eq!(body["tts_warmup_error"], "");
        assert_eq!(body["voice_ready"], !stt_enabled);
        assert!(fixture.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn voice_status_keeps_missing_executable_and_empty_reference_unavailable() {
    let fixture = fixture().await;
    write_fixture_models(&fixture.paths.model_dir);
    let blank = RunningSpeech::new(fixture.paths.clone(), " ", false);
    settled_warmup(&blank).await;
    let blank_body = status_route(&blank).await;
    blank.stop().await;
    assert_eq!(blank_body["tts_available"], false);
    assert_eq!(
        blank_body["tts_reason"],
        "Local speech requires a nonempty reference transcript"
    );

    std::fs::remove_file(&fixture.paths.executable).unwrap();
    let missing = RunningSpeech::new(fixture.paths.clone(), "fixture transcript", false);
    settled_warmup(&missing).await;
    let missing_body = status_route(&missing).await;
    missing.stop().await;
    assert_eq!(missing_body["tts_available"], false);
    assert_eq!(
        missing_body["tts_reason"],
        EngineError::LocalUnprovisioned.to_string()
    );
}

#[tokio::test]
async fn voice_status_keeps_damaged_cache_unavailable() {
    let fixture = fixture().await;
    write_fixture_models(&fixture.paths.model_dir);
    write_model(&fixture.paths.model_dir, FIRST_MISSING, b"abd");
    let running = RunningSpeech::new(fixture.paths.clone(), "fixture transcript", false);
    settled_warmup(&running).await;
    let body = status_route(&running).await;
    running.stop().await;
    assert_eq!(body["tts_available"], false);
    let reason = body["tts_reason"].as_str().unwrap();
    assert!(!reason.is_empty());
    assert!(!reason.contains(fixture.dir.path().to_str().unwrap()));
}

#[tokio::test]
async fn warmup_uses_all_seven_valid_cached_files_without_fetching() {
    let mut fixture = fixture().await;
    write_fixture_models(&fixture.paths.model_dir);
    let engine = fixture.engine();
    let ready = timeout(BOUND, engine.ready()).await.unwrap();
    timeout(BOUND, engine.unload()).await.unwrap();
    assert!(ready.is_ok());
    assert_eq!(
        std::fs::read_to_string(fixture.dir.path().join("starts")).unwrap(),
        "start\n"
    );
    assert!(fixture.requests.try_recv().is_err());
}

async fn probe_damaged_cache(fixture: &mut Fixture) -> (bool, bool) {
    let engine = fixture.engine();
    let ready = timeout(BOUND, engine.ready()).await;
    let synthesis_refused = match engine.synthesize("first").await {
        Ok(mut speech) => matches!(timeout(BOUND, speech.next()).await, Ok(Some(Err(_)))),
        Err(_) => true,
    };
    timeout(BOUND, engine.unload()).await.unwrap();
    assert!(
        fixture.requests.try_recv().is_err(),
        "bad cache is never refetched"
    );
    assert!(!fixture.spawned(), "bad cache is never opened by a child");
    (matches!(ready, Ok(Err(_))), synthesis_refused)
}

#[tokio::test]
async fn existing_cache_accepts_owner_writable_model_files() {
    let fixture = fixture().await;
    write_fixture_models(&fixture.paths.model_dir);
    let path = fixture.paths.model_dir.join(FIRST_MISSING);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let engine = fixture.engine();
    let ready = timeout(BOUND, engine.ready()).await.unwrap();
    engine.unload().await;
    assert!(ready.is_ok(), "0644 is valid inside the private cache");
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o644);
}

#[tokio::test]
async fn existing_cache_refuses_group_or_world_writable_model_files() {
    for mode in [0o620, 0o602, 0o664, 0o646] {
        let mut fixture = fixture().await;
        write_fixture_models(&fixture.paths.model_dir);
        let path = fixture.paths.model_dir.join(FIRST_MISSING);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(probe_damaged_cache(&mut fixture).await, (true, true));
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, mode);
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn existing_cache_refuses_model_files_with_write_acl() {
    let mut fixture = fixture().await;
    write_fixture_models(&fixture.paths.model_dir);
    let path = fixture.paths.model_dir.join(FIRST_MISSING);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let status = std::process::Command::new("/bin/chmod")
        .args(["+a", "everyone allow write"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success(), "add synthetic write ACL");
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o644);
    assert_eq!(probe_damaged_cache(&mut fixture).await, (true, true));
}

#[tokio::test]
async fn existing_cache_refuses_hard_linked_model_files() {
    let mut fixture = fixture().await;
    write_fixture_models(&fixture.paths.model_dir);
    let path = fixture.paths.model_dir.join(FIRST_MISSING);
    let link = fixture.dir.path().join("linked-model");
    std::fs::hard_link(&path, &link).unwrap();
    assert_eq!(probe_damaged_cache(&mut fixture).await, (true, true));
    assert_eq!(std::fs::read(path).unwrap(), BYTES);
    assert_eq!(std::fs::read(link).unwrap(), BYTES);
}

#[tokio::test]
async fn existing_cache_refuses_nonprivate_model_folders() {
    for name in ["", "speech_tokenizer"] {
        let mut fixture = fixture().await;
        write_fixture_models(&fixture.paths.model_dir);
        let path = fixture.paths.model_dir.join(name);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(probe_damaged_cache(&mut fixture).await, (true, true));
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o755);
    }
}

#[tokio::test]
async fn existing_cache_with_wrong_digest_is_refused_and_left_alone() {
    let mut fixture = fixture().await;
    write_fixture_models(&fixture.paths.model_dir);
    write_model(&fixture.paths.model_dir, FIRST_MISSING, b"abd");
    let result = probe_damaged_cache(&mut fixture).await;
    assert_eq!(
        result,
        (true, true),
        "warmup and first synthesis must refuse"
    );
    assert_eq!(
        std::fs::read(fixture.paths.model_dir.join(FIRST_MISSING)).unwrap(),
        b"abd"
    );
}

#[tokio::test]
async fn existing_cache_with_symlink_to_valid_bytes_is_refused_and_left_alone() {
    let mut fixture = fixture().await;
    write_fixture_models(&fixture.paths.model_dir);
    let cached = fixture.paths.model_dir.join(FIRST_MISSING);
    let outside = fixture.dir.path().join("outside-model");
    write_model(fixture.dir.path(), "outside-model", BYTES);
    std::fs::remove_file(&cached).unwrap();
    std::os::unix::fs::symlink(&outside, &cached).unwrap();

    let result = probe_damaged_cache(&mut fixture).await;
    assert_eq!(
        result,
        (true, true),
        "warmup and first synthesis must refuse"
    );
    assert_eq!(std::fs::read_link(cached).unwrap(), outside);
    assert_eq!(std::fs::read(outside).unwrap(), BYTES);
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
