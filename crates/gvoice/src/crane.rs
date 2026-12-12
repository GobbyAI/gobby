//! The adapter for an operator-run Crane speech server at `tts_crane_url`.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::BytesMut;
use futures_util::stream;
use gobby_core::route_family::BoxFut;
use reqwest::header::{CONTENT_TYPE, HeaderMap};
use reqwest::{Client, RequestBuilder, Response, Url};
use serde_json::json;
use tokio::sync::mpsc::{self, Sender};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::{TaskTracker, task_tracker::TaskTrackerToken};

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
    /// Maximum reference WAV file size in bytes.
    pub reference_max_bytes: NonZeroUsize,
    /// Maximum number of PCM chunks buffered for one reply.
    pub reply_queue_capacity: NonZeroUsize,
}

impl CraneLimits {
    /// Builds the limits if both values are positive.
    pub fn new(reference_max_bytes: usize, reply_queue_capacity: usize) -> Option<Self> {
        Some(Self {
            reference_max_bytes: NonZeroUsize::new(reference_max_bytes)?,
            reply_queue_capacity: NonZeroUsize::new(reply_queue_capacity)?,
        })
    }
}

/// The Crane engine.
pub struct CraneEngine {
    settings: CraneSettings,
    generation: Mutex<Option<ClientGeneration>>,
}

#[derive(Clone)]
struct ClientGeneration {
    client: Client,
    cancel: CancellationToken,
    requests: TaskTracker,
}

impl CraneEngine {
    /// An engine for `settings`.
    pub fn new(settings: CraneSettings) -> Self {
        Self {
            settings,
            generation: Mutex::new(None),
        }
    }

    /// Accepts configured limits at the engine boundary ahead of preflight enforcement.
    pub fn with_limits(settings: CraneSettings, _limits: CraneLimits) -> Self {
        Self::new(settings)
    }

    fn acquire(&self) -> Result<(ClientGeneration, TaskTrackerToken), EngineError> {
        let mut slot = self
            .generation
            .lock()
            .map_err(|_| EngineError::Unavailable)?;
        if slot.is_none() {
            let client = Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(self.settings.connect_timeout)
                .read_timeout(self.settings.io_timeout)
                .build()
                .map_err(|_| EngineError::Upstream)?;
            *slot = Some(ClientGeneration {
                client,
                cancel: CancellationToken::new(),
                requests: TaskTracker::new(),
            });
        }
        let generation = slot.as_ref().ok_or(EngineError::Unavailable)?;
        // Register while holding the same lock unload uses to retire this generation.
        Ok((generation.clone(), generation.requests.token()))
    }

    async fn reference(&self) -> Result<(Vec<u8>, &str), EngineError> {
        let transcript = self.settings.reference_text.trim();
        if transcript.is_empty() {
            return Err(EngineError::InvalidReference);
        }
        let path =
            expand_home(&self.settings.reference_audio).ok_or(EngineError::InvalidReference)?;
        let wav = tokio::fs::read(path)
            .await
            .map_err(|_| EngineError::InvalidReference)?;
        validate_wav(&wav).ok_or(EngineError::InvalidReference)?;
        Ok((wav, transcript))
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

    async fn request(
        &self,
        request: RequestBuilder,
        cancel: &CancellationToken,
    ) -> Result<Response, EngineError> {
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(EngineError::Unavailable),
            result = timeout(self.settings.io_timeout, request.send()) => {
                result.map_err(|_| EngineError::Upstream)?.map_err(|_| EngineError::Upstream)?
            }
        };
        if !response.status().is_success() {
            return Err(EngineError::Upstream);
        }
        Ok(response)
    }
}

impl SpeechEngine for CraneEngine {
    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        Box::pin(async {
            self.reference().await?;
            let url = self.endpoint("ready")?;
            let (generation, _lease) = self.acquire()?;
            self.request(generation.client.get(url), &generation.cancel)
                .await?;
            Ok(())
        })
    }

    fn synthesize<'a>(&'a self, text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        Box::pin(async move {
            if text.trim().is_empty() {
                return Ok(Box::pin(stream::empty()) as SpeechStream);
            }
            let (wav, transcript) = self.reference().await?;
            let url = self.endpoint("v1/audio/speech")?;
            let reference_url = tokio::task::spawn_blocking(move || {
                let mut url = String::from("data:audio/wav;base64,");
                STANDARD.encode_string(wav, &mut url);
                url
            })
            .await
            .map_err(|_| EngineError::Unavailable)?;
            let (generation, lease) = self.acquire()?;
            let request = generation.client.post(url).json(&json!({
                "model": MODEL,
                "input": text,
                "reference_audio": reference_url,
                "reference_text": transcript,
                "stream": true,
                "response_format": "pcm",
            }));
            let response = self.request(request, &generation.cancel).await?;
            let rate = sample_rate(response.headers())?;
            Ok(pcm_stream(response, rate, generation.cancel, lease))
        })
    }

    fn unload(&self) -> BoxFut<'_, ()> {
        Box::pin(async {
            let generation = self.generation.lock().ok().and_then(|mut slot| slot.take());
            if let Some(generation) = generation {
                generation.cancel.cancel();
                generation.requests.close();
                generation.requests.wait().await;
            }
        })
    }
}

fn expand_home(path: &Path) -> Option<PathBuf> {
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
) -> SpeechStream {
    let (tx, rx) = mpsc::channel(1);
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
