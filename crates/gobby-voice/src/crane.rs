//! The adapter for an operator-run Crane speech server at `tts_crane_url`.

use std::fs::{self, File};
use std::io::{self, Read};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::BytesMut;
use futures_util::stream;
use gobby_core::config::exact_key_default;
use gobby_core::route_family::BoxFut;
use reqwest::header::{CONTENT_TYPE, HeaderMap};
use reqwest::{Client, RequestBuilder, Response, Url};
use serde_json::json;
use tokio::sync::{Semaphore, mpsc, mpsc::Sender};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::{AbortOnDropHandle, TaskTracker, task_tracker::TaskTrackerToken};

use crate::engine::{EngineError, SpeechChunk, SpeechEngine, SpeechStream};

/// Python's connect timeout for the Crane client (src/gobby/voice/tts_crane.py:67).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Python's read, write and pool timeout for the Crane client (src/gobby/voice/tts_crane.py:67).
const IO_TIMEOUT: Duration = Duration::from_secs(120);
const MODEL: &str = "Qwen3-TTS-12Hz-0.6B-Base";
const PCM_SUBFORMAT: &[u8; 16] =
    b"\x01\x00\x00\x00\x00\x00\x10\x00\x80\x00\x00\xaa\x00\x38\x9b\x71";

/// Operator configuration for the Crane server. No request supplies any of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CraneSettings {
    /// The server's base URL.
    pub url: String,
    /// The reference WAV the server clones the voice from.
    pub reference_audio: PathBuf,
    /// The transcript of the reference WAV.
    pub reference_text: String,
    /// The connect timeout.
    pub connect_timeout: Duration,
    /// The read, write and pool timeout.
    pub io_timeout: Duration,
}

impl CraneSettings {
    /// Settings with Python's timeouts.
    pub fn new(
        url: impl Into<String>,
        reference_audio: impl Into<PathBuf>,
        reference_text: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            reference_audio: reference_audio.into(),
            reference_text: reference_text.into(),
            connect_timeout: CONNECT_TIMEOUT,
            io_timeout: IO_TIMEOUT,
        }
    }
}

/// Operator limits for Crane reference preflight and reply buffering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CraneLimits {
    reference_max_bytes: NonZeroUsize,
    reply_queue_capacity: NonZeroUsize,
}

impl CraneLimits {
    /// Builds positive limits, refusing a queue beyond Tokio's permit capacity.
    pub fn new(reference_max_bytes: usize, reply_queue_capacity: usize) -> Option<Self> {
        if reply_queue_capacity > Semaphore::MAX_PERMITS {
            return None;
        }
        Some(Self {
            reference_max_bytes: NonZeroUsize::new(reference_max_bytes)?,
            reply_queue_capacity: NonZeroUsize::new(reply_queue_capacity)?,
        })
    }

    fn catalog_defaults() -> Option<Self> {
        fn size(key: &str) -> Option<usize> {
            usize::try_from(exact_key_default(key)?.as_u64()?).ok()
        }
        Self::new(
            size("voice.tts_crane_reference_max_bytes")?,
            size("voice.tts_crane_reply_queue_capacity")?,
        )
    }
}

/// The Crane engine.
pub struct CraneEngine {
    settings: CraneSettings,
    limits: Option<CraneLimits>,
    generation: Mutex<GenerationSlot>,
    #[cfg(test)]
    preflight_gate: Mutex<Option<tests::PreflightGate>>,
    #[cfg(test)]
    queue_probe: Mutex<Option<tokio::sync::oneshot::Sender<usize>>>,
}

#[derive(Default)]
struct GenerationSlot {
    active: Option<ClientGeneration>,
    closed: bool,
}

#[derive(Clone)]
struct ClientGeneration {
    client: Client,
    cancel: CancellationToken,
    requests: TaskTracker,
}

impl CraneEngine {
    /// An engine for `settings` with the registered config defaults.
    pub fn new(settings: CraneSettings) -> Self {
        Self::build(settings, CraneLimits::catalog_defaults())
    }

    /// An engine for `settings` with operator-selected limits.
    pub fn with_limits(settings: CraneSettings, limits: CraneLimits) -> Self {
        Self::build(settings, Some(limits))
    }

    fn build(settings: CraneSettings, limits: Option<CraneLimits>) -> Self {
        Self {
            settings,
            limits,
            generation: Mutex::default(),
            #[cfg(test)]
            preflight_gate: Mutex::new(None),
            #[cfg(test)]
            queue_probe: Mutex::new(None),
        }
    }

    fn acquire(&self) -> Result<(ClientGeneration, TaskTrackerToken), EngineError> {
        let mut slot = self
            .generation
            .lock()
            .map_err(|_| EngineError::Unavailable)?;
        if slot.closed {
            return Err(EngineError::Unavailable);
        }
        if slot.active.is_none() {
            let client = Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(self.settings.connect_timeout)
                .read_timeout(self.settings.io_timeout)
                .build()
                .map_err(|_| EngineError::Upstream)?;
            slot.active = Some(ClientGeneration {
                client,
                cancel: CancellationToken::new(),
                requests: TaskTracker::new(),
            });
        }
        let generation = slot.active.as_ref().ok_or(EngineError::Unavailable)?;
        // Register while holding the same lock unload uses to retire this generation.
        Ok((generation.clone(), generation.requests.token()))
    }

    async fn retire_generation(&self, close: bool) {
        let generation = self.generation.lock().ok().and_then(|mut slot| {
            slot.closed |= close;
            slot.active.take()
        });
        if let Some(generation) = generation {
            generation.cancel.cancel();
            generation.requests.close();
            generation.requests.wait().await;
        }
    }

    fn reference_preflight(
        &self,
        limits: CraneLimits,
    ) -> Result<(ClientGeneration, ReferencePreflight), EngineError> {
        let transcript = self.settings.reference_text.trim();
        if transcript.is_empty() {
            return Err(EngineError::InvalidReference);
        }
        let path =
            expand_home(&self.settings.reference_audio).ok_or(EngineError::InvalidReference)?;
        let (generation, lease) = self.acquire()?;
        let preflight = ReferencePreflight {
            path,
            transcript: transcript.to_owned(),
            max_bytes: limits.reference_max_bytes,
            cancel: generation.cancel.clone(),
            lease,
            #[cfg(test)]
            gate: self.preflight_gate.lock().expect("preflight gate").take(),
        };
        Ok((generation, preflight))
    }

    fn endpoint(&self, path: &str) -> Result<Url, EngineError> {
        let mut base = Url::parse(self.settings.url.trim_end_matches('/'))
            .map_err(|_| EngineError::Upstream)?;
        if !matches!(base.scheme(), "http" | "https")
            || base.host().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(EngineError::Upstream);
        }
        // Preserve a configured mount path when joining relative endpoints.
        base.path_segments_mut()
            .map_err(|()| EngineError::Upstream)?
            .pop_if_empty()
            .push("");
        base.join(path).map_err(|_| EngineError::Upstream)
    }
}

impl SpeechEngine for CraneEngine {
    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        Box::pin(async {
            let limits = self.limits.ok_or(EngineError::Unavailable)?;
            let (generation, preflight) = self.reference_preflight(limits)?;
            let url = self.endpoint("ready");
            let io_timeout = self.settings.io_timeout;
            let job = tokio::spawn(async move {
                let ((), _lease) = preflight.prepare(|_, _| Ok(())).await?;
                request(generation.client.get(url?), &generation.cancel, io_timeout).await?;
                Ok(())
            });
            AbortOnDropHandle::new(job)
                .await
                .map_err(|_| EngineError::Unavailable)?
        })
    }

    fn synthesize<'a>(&'a self, text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        Box::pin(async move {
            if text.trim().is_empty() {
                return Ok(Box::pin(stream::empty()) as SpeechStream);
            }
            let limits = self.limits.ok_or(EngineError::Unavailable)?;
            let (generation, preflight) = self.reference_preflight(limits)?;
            let url = self.endpoint("v1/audio/speech");
            let io_timeout = self.settings.io_timeout;
            let text = text.to_owned();
            #[cfg(test)]
            let queue_probe = self.queue_probe.lock().expect("queue probe").take();
            // Drive the tracked operation even when its caller is not polling the returned future.
            let job = tokio::spawn(async move {
                let (body, lease) = preflight
                    .prepare(move |wav, transcript| speech_payload(wav, transcript, text))
                    .await?;
                let post = generation
                    .client
                    .post(url?)
                    .header(CONTENT_TYPE, "application/json")
                    .body(body);
                let response = request(post, &generation.cancel, io_timeout).await?;
                let rate = sample_rate(response.headers())?;
                Ok(pcm_stream(
                    response,
                    rate,
                    generation.cancel,
                    lease,
                    limits.reply_queue_capacity,
                    #[cfg(test)]
                    queue_probe,
                ))
            });
            AbortOnDropHandle::new(job)
                .await
                .map_err(|_| EngineError::Unavailable)?
        })
    }

    fn unload(&self) -> BoxFut<'_, ()> {
        Box::pin(self.retire_generation(false))
    }

    fn close(&self) -> BoxFut<'_, ()> {
        Box::pin(self.retire_generation(true))
    }
}

struct ReferencePreflight {
    path: PathBuf,
    transcript: String,
    max_bytes: NonZeroUsize,
    cancel: CancellationToken,
    lease: TaskTrackerToken,
    #[cfg(test)]
    gate: Option<tests::PreflightGate>,
}

impl ReferencePreflight {
    async fn prepare<T: Send + 'static>(
        self,
        encode: impl FnOnce(Vec<u8>, String) -> Result<T, EngineError> + Send + 'static,
    ) -> Result<(T, TaskTrackerToken), EngineError> {
        let cancel = self.cancel.clone();
        let job = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(gate) = self.gate {
                gate.pause();
            }
            let wav = read_reference_wav(&self.path, self.max_bytes, &self.cancel)?;
            let payload = encode(wav, self.transcript)?;
            Ok((payload, self.lease))
        });
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(EngineError::Unavailable),
            result = job => result.map_err(|_| EngineError::Unavailable)?,
        }
    }
}

fn speech_payload(wav: Vec<u8>, transcript: String, text: String) -> Result<Vec<u8>, EngineError> {
    let mut reference_audio = String::from("data:audio/wav;base64,");
    STANDARD.encode_string(wav, &mut reference_audio);
    serde_json::to_vec(&json!({
        "model": MODEL,
        "input": text,
        "reference_audio": reference_audio,
        "reference_text": transcript,
        "stream": true,
        "response_format": "pcm",
    }))
    .map_err(|_| EngineError::Upstream)
}

async fn request(
    request: RequestBuilder,
    cancel: &CancellationToken,
    io_timeout: Duration,
) -> Result<Response, EngineError> {
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(EngineError::Unavailable),
        result = timeout(io_timeout, request.send()) => {
            result.map_err(|_| EngineError::Upstream)?.map_err(|_| EngineError::Upstream)?
        }
    };
    if !response.status().is_success() {
        return Err(EngineError::Upstream);
    }
    Ok(response)
}

struct ReferenceReader<'a> {
    file: File,
    cancel: &'a CancellationToken,
}

impl Read for ReferenceReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::other("reference preflight cancelled"));
        }
        self.file.read(bytes)
    }
}

fn read_reference_wav(
    path: &Path,
    max_bytes: NonZeroUsize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Unavailable);
    }
    let limit = u64::try_from(max_bytes.get()).map_err(|_| EngineError::InvalidReference)?;
    let admit = |metadata: fs::Metadata| {
        (metadata.is_file() && metadata.len() <= limit)
            .then_some(metadata.len())
            .ok_or(EngineError::InvalidReference)
    };
    admit(fs::metadata(path).map_err(|_| EngineError::InvalidReference)?)?;
    let file = File::open(path).map_err(|_| EngineError::InvalidReference)?;
    let len = admit(file.metadata().map_err(|_| EngineError::InvalidReference)?)?;
    let mut reader = ReferenceReader { file, cancel }.take(limit);
    let mut wav =
        Vec::with_capacity(usize::try_from(len).map_err(|_| EngineError::InvalidReference)?);
    let result = reader.read_to_end(&mut wav).and_then(|_| {
        // A file can grow after the handle check. Read only enough to detect overflow.
        if reader.limit() == 0 && reader.into_inner().read(&mut [0])? != 0 {
            return Err(io::Error::other("reference exceeds configured size"));
        }
        Ok(())
    });
    if cancel.is_cancelled() {
        return Err(EngineError::Unavailable);
    }
    result.map_err(|_| EngineError::InvalidReference)?;
    validate_wav(&wav).ok_or(EngineError::InvalidReference)?;
    Ok(wav)
}

pub(crate) fn expand_home(path: &Path) -> Option<PathBuf> {
    if let Ok(relative) = path.strip_prefix("~") {
        Some(std::env::home_dir()?.join(relative))
    } else {
        Some(path.to_path_buf())
    }
}

fn le_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn wav_frame_size(format: &[u8]) -> Option<usize> {
    match le_u16(format, 0)? {
        1 => (),
        0xfffe if le_u16(format, 16)? >= 22 && format.get(24..40)? == PCM_SUBFORMAT => (),
        _ => return None,
    }
    let channels = usize::from(le_u16(format, 2)?);
    let bits = usize::from(le_u16(format, 14)?);
    let frame_size = channels.checked_mul(bits.div_ceil(8))?;
    (frame_size != 0 && frame_size == usize::from(le_u16(format, 12)?)).then_some(frame_size)
}

fn validate_wav(wav: &[u8]) -> Option<()> {
    if wav.get(..4)? != b"RIFF" || wav.get(8..12)? != b"WAVE" {
        return None;
    }
    let riff_size = usize::try_from(le_u32(wav, 4)?).ok()?;
    let mut chunks = wav.get(12..8usize.checked_add(riff_size)?)?;
    let mut frame_size = None;
    while !chunks.is_empty() {
        let chunk_size = usize::try_from(le_u32(chunks, 4)?).ok()?;
        let end = 8usize.checked_add(chunk_size)?;
        let payload = chunks.get(8..end)?;
        match chunks.get(..4)? {
            b"fmt " => frame_size = Some(wav_frame_size(payload)?),
            b"data" => {
                return (!payload.is_empty() && payload.len().is_multiple_of(frame_size?))
                    .then_some(());
            }
            _ => (),
        }
        chunks = chunks.get(end.checked_add(chunk_size % 2)?..)?;
    }
    None
}

fn sample_rate(headers: &HeaderMap) -> Result<u32, EngineError> {
    let mime = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim);
    if mime != Some("audio/pcm")
        || headers
            .get("x-audio-channels")
            .map(|value| value.as_bytes())
            != Some(b"1")
        || headers.get("x-audio-format").map(|value| value.as_bytes()) != Some(b"s16le")
    {
        return Err(EngineError::InvalidStream);
    }
    headers
        .get("x-sample-rate")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|value| value.parse().ok())
        .filter(|rate| (8_000..=192_000).contains(rate))
        .ok_or(EngineError::InvalidStream)
}

fn pcm_stream(
    mut response: Response,
    rate: u32,
    cancel: CancellationToken,
    lease: TaskTrackerToken,
    queue_capacity: NonZeroUsize,
    #[cfg(test)] queue_probe: Option<tokio::sync::oneshot::Sender<usize>>,
) -> SpeechStream {
    let (tx, rx) = mpsc::channel(queue_capacity.get());
    #[cfg(test)]
    if let Some(probe) = queue_probe {
        let _ = probe.send(rx.max_capacity());
    }
    let worker_cancel = cancel.clone();
    tokio::spawn(async move {
        // Keep the response in the worker so unload or receiver drop releases even an unpolled body.
        tokio::select! {
            biased;
            _ = worker_cancel.cancelled() => (),
            _ = tx.closed() => (),
            () = async {
                if let Err(error) = forward_pcm(&mut response, rate, &tx).await {
                    let _ = tx.send(Err(error)).await;
                }
            } => (),
        }
        drop(response);
        drop(lease);
    });
    Box::pin(stream::unfold(
        (rx, cancel),
        |(mut rx, cancel)| async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                item = rx.recv() => item.map(|item| (item, (rx, cancel))),
            }
        },
    ))
}

async fn forward_pcm(
    response: &mut Response,
    sample_rate: u32,
    tx: &Sender<Result<SpeechChunk, EngineError>>,
) -> Result<(), EngineError> {
    // Half a second of mono 16-bit samples takes one sample-rate's worth of bytes.
    let startup_bytes = sample_rate as usize;
    let mut pending = BytesMut::with_capacity(startup_bytes);
    let mut started = false;
    while let Some(chunk) = response.chunk().await.map_err(|_| EngineError::Upstream)? {
        pending.extend_from_slice(&chunk);
        let even_length = pending.len() - pending.len() % 2;
        if even_length != 0 && (started || even_length >= startup_bytes) {
            let pcm = pending.split_to(even_length).freeze();
            if tx.send(Ok(SpeechChunk { pcm, sample_rate })).await.is_err() {
                return Ok(());
            }
            started = true;
        }
    }
    if !pending.len().is_multiple_of(2) || (!started && pending.is_empty()) {
        return Err(EngineError::InvalidStream);
    }
    if !pending.is_empty() {
        let pcm = pending.freeze();
        let _ = tx.send(Ok(SpeechChunk { pcm, sample_rate })).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::body::Body;
    use axum::http::Response;
    use futures_util::StreamExt;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    use super::{CraneEngine, CraneLimits, CraneSettings, EngineError, SpeechEngine, timeout};

    const WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    const WAV: &[u8] = b"RIFF\x2a\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\xc0\x5d\x00\x00\x80\xbb\x00\x00\x02\x00\x10\x00data\x06\x00\x00\x00\x01\x00\x02\x00\x03\x00";

    #[tokio::test]
    async fn permanent_close_refuses_late_generation_admission_and_idle_remains_reusable() {
        let engine = CraneEngine::new(CraneSettings::new(
            "http://127.0.0.1:1",
            "fixture.wav",
            "fixture",
        ));
        let (_, lease) = engine.acquire().expect("initial generation");
        drop(lease);
        engine.retire_idle().await;
        let (existing, lease) = engine.acquire().expect("generation reopened after idle");
        drop(lease);
        let (resume, paused) = oneshot::channel();
        let late_admission = async {
            paused.await.expect("resume after close");
            engine.acquire()
        };
        tokio::pin!(late_admission);
        assert!(futures_util::poll!(&mut late_admission).is_pending());
        engine.close().await;
        assert!(existing.cancel.is_cancelled());
        resume.send(()).expect("resume late admission");
        assert_eq!(late_admission.await.err(), Some(EngineError::Unavailable));
        assert!(
            engine
                .generation
                .lock()
                .expect("generation")
                .active
                .is_none()
        );
    }

    pub(super) struct PreflightGate {
        entered: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    }

    impl PreflightGate {
        pub(super) fn pause(self) {
            let _ = self.entered.send(());
            let _ = self.release.blocking_recv();
        }
    }

    struct Fixture {
        settings: CraneSettings,
        posts: Arc<AtomicUsize>,
        server: JoinHandle<()>,
        _home: tempfile::TempDir,
    }

    impl Fixture {
        async fn new() -> Self {
            let home = tempfile::tempdir().expect("fixture tempdir");
            let path = home.path().join("reference.wav");
            std::fs::write(&path, WAV).expect("fixture WAV");
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind fake");
            let url = format!("http://{}", listener.local_addr().expect("fake address"));
            let posts = Arc::new(AtomicUsize::new(0));
            let counted = posts.clone();
            let router = Router::new().route(
                "/v1/audio/speech",
                axum::routing::post(move || {
                    let counted = counted.clone();
                    async move {
                        counted.fetch_add(1, Ordering::Relaxed);
                        Response::builder()
                            .header("content-type", "audio/pcm")
                            .header("x-audio-channels", "1")
                            .header("x-audio-format", "s16le")
                            .header("x-sample-rate", "24000")
                            .body(Body::from(&b"\x01\x00"[..]))
                            .expect("fake PCM reply")
                    }
                }),
            );
            let server = tokio::spawn(async move {
                axum::serve(listener, router).await.expect("serve fake");
            });
            Self {
                settings: CraneSettings::new(url, path, "Reference."),
                posts,
                server,
                _home: home,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    async fn actual_reply_queue_capacity(engine: &mut CraneEngine) -> usize {
        let (send, recv) = oneshot::channel();
        *engine.queue_probe.get_mut().expect("queue probe") = Some(send);
        let stream = timeout(WAIT, engine.synthesize("Hello."))
            .await
            .expect("synthesis deadline")
            .expect("synthesis response");
        let capacity = timeout(WAIT, recv)
            .await
            .expect("queue creation deadline")
            .expect("queue capacity");
        drop(stream);
        capacity
    }

    #[tokio::test]
    async fn default_reply_queue_buffers_one_chunk() {
        let fixture = Fixture::new().await;
        let mut engine = CraneEngine::new(fixture.settings.clone());
        assert_eq!(actual_reply_queue_capacity(&mut engine).await, 1);
    }

    #[tokio::test]
    async fn overridden_reply_queue_capacity_is_honored() {
        let fixture = Fixture::new().await;
        let limits = CraneLimits::new(WAV.len(), 3).expect("positive fixture limits");
        let mut engine = CraneEngine::with_limits(fixture.settings.clone(), limits);
        assert_eq!(actual_reply_queue_capacity(&mut engine).await, 3);
    }

    #[tokio::test]
    async fn unload_cancels_reference_preflight_before_post() {
        let fixture = Fixture::new().await;
        let mut engine = CraneEngine::new(fixture.settings.clone());
        let (entered, observed) = oneshot::channel();
        let (release, gate) = oneshot::channel();
        *engine.preflight_gate.get_mut().expect("preflight gate") = Some(PreflightGate {
            entered,
            release: gate,
        });

        let mut synthesis = engine.synthesize("Retired.");
        tokio::select! {
            phase = timeout(WAIT, observed) => phase.expect("preflight deadline").expect("preflight entered"),
            _ = &mut synthesis => panic!("synthesis skipped the preflight gate"),
        }
        let mut unload = engine.unload();
        let pending = futures_util::poll!(&mut unload).is_pending();
        release.send(()).expect("release reference preflight");
        let (retired, ()) = timeout(WAIT, async {
            tokio::join!(synthesis, async {
                if pending {
                    unload.await;
                }
            })
        })
        .await
        .expect("unload and retired synthesis finish");

        assert_eq!(retired.err(), Some(EngineError::Unavailable));
        assert_eq!(fixture.posts.load(Ordering::Relaxed), 0);
        let mut live = timeout(WAIT, engine.synthesize("New."))
            .await
            .expect("new synthesis deadline")
            .expect("new synthesis after unload");
        assert!(
            timeout(WAIT, live.next())
                .await
                .expect("PCM deadline")
                .expect("PCM item")
                .is_ok()
        );
        assert_eq!(fixture.posts.load(Ordering::Relaxed), 1);
    }
}
