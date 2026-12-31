//! Speech-to-text engine contract for the Voice family.

pub mod artifact;
pub mod artifact_client;
pub mod artifact_resolver;
pub mod lazy_whisper;

#[cfg(test)]
#[path = "stt/decoder_tests.rs"]
mod decoder_tests;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use std::sync::Arc;
use std::time::Instant;

use gobby_core::child::{
    CancelSignal, Capture, ChildSpec, Cleanup, LeaderExit, LookupMode, RunOutcome, RunSpec,
    resolve_executable, run,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use tokio::sync::Mutex;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use tokio_util::sync::CancellationToken;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use artifact_resolver::DownloadLimits;
#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use lazy_whisper::WhisperLoadControl;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use lazy_whisper::{LazyWhisper, NativeWhisper};

/// The operation an engine performs on the input speech.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptionTask {
    /// Recognize speech in its original language.
    Transcribe,
    /// Translate speech to English.
    Translate,
}

/// Encoded audio and options for one speech-to-text request.
pub struct TranscribeRequest<'a> {
    /// The encoded audio bytes.
    pub audio: &'a [u8],
    /// The media type of the encoded audio.
    pub mime_type: &'a str,
    /// The task to perform.
    pub task: TranscriptionTask,
    /// An optional source-language hint.
    pub language: Option<&'a str>,
    /// An optional initial prompt.
    pub prompt: Option<&'a str>,
    /// The caller's deadline for the whole transcription, including audio decoding.
    pub deadline: Instant,
}

/// One recognized text segment, with offsets in seconds on the original audio timeline.
#[derive(Debug, PartialEq)]
pub struct TranscriptSegment {
    /// The segment text.
    pub text: String,
    /// The start offset when supplied by the engine.
    pub start: Option<f64>,
    /// The end offset when supplied by the engine.
    pub end: Option<f64>,
}

/// The result of recognizing or translating one audio request.
#[derive(Debug, PartialEq)]
pub struct Transcription {
    /// The full text.
    pub text: String,
    /// Segments in playback order, if the engine supplies them.
    pub segments: Vec<TranscriptSegment>,
    /// The source language, if known.
    pub language: Option<String>,
    /// The task the engine performed.
    pub task: TranscriptionTask,
}

/// A speech-to-text failure with a fixed message that carries no audio or transcript data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SttError {
    /// The engine or a required dependency is unavailable.
    #[error("speech-to-text engine unavailable")]
    Unavailable,
    /// The encoded input is below the minimum size for its format.
    #[error("speech-to-text audio is too short")]
    TooShort,
    /// The encoded input cannot be admitted or decoded.
    #[error("invalid speech-to-text audio")]
    InvalidAudio,
    /// The operation exceeded its deadline.
    #[error("speech-to-text timed out")]
    Timeout,
    /// The engine failed to produce a result.
    #[error("speech-to-text failed")]
    Failed,
}

/// A speech-to-text engine owned by Voice.
pub trait SttEngine: Send + Sync {
    /// Check runtime availability without spawning a child or accessing model files or the network.
    fn is_available(&self) -> bool;

    /// Load the configured model without requiring a recorded utterance.
    fn warm_model<'a>(
        &'a self,
        _settings: WhisperSettings<'a>,
    ) -> BoxFut<'a, Result<(), SttError>> {
        Box::pin(async { Err(SttError::Unavailable) })
    }

    /// Evict the idle model while retaining the engine for future requests.
    fn unload_model(&self) {}

    /// Decode the request audio and perform its requested speech-to-text task.
    fn transcribe<'a>(
        &'a self,
        request: TranscribeRequest<'a>,
    ) -> BoxFut<'a, Result<Transcription, SttError>>;

    /// Transcribe using the request's active Whisper model and device settings.
    fn transcribe_configured<'a>(
        &'a self,
        request: TranscribeRequest<'a>,
        _settings: WhisperSettings<'a>,
    ) -> BoxFut<'a, Result<Transcription, SttError>> {
        self.transcribe(request)
    }

    /// A user-facing cache diagnostic that never exposes filesystem paths.
    fn cache_permissions_reason(&self) -> Option<&'static str> {
        None
    }
}

/// A request's native Whisper settings, read from one active config snapshot.
#[derive(Clone, Copy)]
pub struct WhisperSettings<'a> {
    /// Pinned Whisper model size name.
    pub model: &'a str,
    /// Permit Whisper to use a GPU.
    pub use_gpu: bool,
}

impl<'a> WhisperSettings<'a> {
    /// Read the active model and device without doing I/O.
    pub fn from_values(values: &'a Map<String, Value>) -> Self {
        Self {
            model: values
                .get("voice.whisper_model_size")
                .and_then(Value::as_str)
                .unwrap_or("base"),
            use_gpu: values.get("voice.whisper_device").and_then(Value::as_str) != Some("cpu"),
        }
    }

    /// Whether both voice and its speech-to-text capability permit this request.
    pub fn enabled(values: &Map<String, Value>) -> bool {
        values.get("voice.enabled").and_then(Value::as_bool) == Some(true)
            && values
                .get("voice.stt_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true)
    }
}

/// Construct the local Whisper engine from the daemon home and its startup PATH snapshot.
pub fn whisper_engine(
    _home: &Path,
    search_path: &[PathBuf],
) -> Result<Box<dyn SttEngine>, SttError> {
    if !cfg!(unix) {
        return Err(SttError::Unavailable);
    }
    let search_path = std::env::join_paths(search_path).map_err(|_| SttError::Unavailable)?;
    Ok(Box::new(WhisperReadiness {
        search_path,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        native: None,
    }))
}

/// Construct the daemon's shared native engine without filesystem or network access.
pub fn daemon_whisper_engine(
    home: &Path,
    search_path: &[PathBuf],
) -> Result<Box<dyn SttEngine>, SttError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let search_path = std::env::join_paths(search_path).map_err(|_| SttError::Unavailable)?;
        Ok(Box::new(WhisperReadiness {
            search_path,
            native: Some(WhisperInference {
                cache_path: home.join("models/whisper"),
                selected: std::sync::Mutex::default(),
                slot: Arc::new(Mutex::new(())),
            }),
        }))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (home, search_path);
        Err(SttError::Unavailable)
    }
}

struct WhisperReadiness {
    search_path: OsString,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    native: Option<WhisperInference>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct WhisperInference {
    cache_path: PathBuf,
    selected: std::sync::Mutex<Option<WhisperModel>>,
    slot: Arc<Mutex<()>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct WhisperModel {
    name: String,
    use_gpu: bool,
    cache: Arc<LazyWhisper<NativeWhisper>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl WhisperInference {
    fn cache(
        &self,
        settings: WhisperSettings<'_>,
    ) -> Result<Arc<LazyWhisper<NativeWhisper>>, SttError> {
        let mut selected = self.selected.lock().map_err(|_| SttError::Unavailable)?;
        if let Some(model) = selected.as_ref()
            && model.name == settings.model
            && model.use_gpu == settings.use_gpu
        {
            return Ok(Arc::clone(&model.cache));
        }
        let cache = Arc::new(
            LazyWhisper::new(
                self.cache_path.clone(),
                settings.model,
                DownloadLimits::default(),
            )
            .ok_or(SttError::Unavailable)?,
        );
        *selected = Some(WhisperModel {
            name: settings.model.to_owned(),
            use_gpu: settings.use_gpu,
            cache: Arc::clone(&cache),
        });
        Ok(cache)
    }

    async fn load(
        &self,
        settings: WhisperSettings<'_>,
        deadline: Instant,
    ) -> Result<Arc<NativeWhisper>, SttError> {
        self.cache(settings)?
            .initialize_fetching_native(
                deadline.into(),
                settings.use_gpu,
                settings.model.to_owned(),
            )
            .await
            .map_err(|_| {
                if tokio::time::Instant::now() >= deadline.into() {
                    SttError::Timeout
                } else {
                    SttError::Unavailable
                }
            })
    }
}

const PCM_SAMPLE_BYTES: usize = size_of::<i16>();
// Bound per-request memory for compressed audio expansion while allowing up to
// 30 minutes of the decoder's 16 kHz mono output.
const MAX_PCM_BYTES: usize = 30 * 60 * 16_000 * PCM_SAMPLE_BYTES;

impl WhisperReadiness {
    fn ffmpeg(&self) -> Option<OsString> {
        // AbsolutePathOnly ignores the cwd and skips relative and empty PATH entries.
        resolve_executable(
            OsStr::new("ffmpeg"),
            Path::new(""),
            Some(&self.search_path),
            LookupMode::AbsolutePathOnly,
        )
    }
}

impl SttEngine for WhisperReadiness {
    fn cache_permissions_reason(&self) -> Option<&'static str> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.native
                .as_ref()
                .and_then(|native| lazy_whisper::cache_permissions_reason(&native.cache_path))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            None
        }
    }

    fn is_available(&self) -> bool {
        self.ffmpeg().is_some()
    }

    fn warm_model<'a>(&'a self, settings: WhisperSettings<'a>) -> BoxFut<'a, Result<(), SttError>> {
        Box::pin(async move {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let native = self.native.as_ref().ok_or(SttError::Unavailable)?;
                let deadline = Instant::now()
                    .checked_add(DownloadLimits::default().timeout)
                    .ok_or(SttError::Timeout)?;
                native.load(settings, deadline).await.map(|_| ())
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                let _ = settings;
                Err(SttError::Unavailable)
            }
        })
    }

    fn unload_model(&self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(native) = &self.native {
            let retired = native
                .selected
                .lock()
                .ok()
                .and_then(|mut selected| selected.take());
            drop(retired);
        }
    }

    fn transcribe<'a>(
        &'a self,
        request: TranscribeRequest<'a>,
    ) -> BoxFut<'a, Result<Transcription, SttError>> {
        self.transcribe_configured(
            request,
            WhisperSettings {
                model: "base",
                use_gpu: true,
            },
        )
    }

    fn transcribe_configured<'a>(
        &'a self,
        request: TranscribeRequest<'a>,
        settings: WhisperSettings<'a>,
    ) -> BoxFut<'a, Result<Transcription, SttError>> {
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = settings;
        Box::pin(async move {
            let mime_type = request
                .mime_type
                .split_once(';')
                .map_or(request.mime_type, |(essence, _)| essence)
                .trim();
            let minimum = match mime_type {
                "audio/wav" | "audio/x-wav" => 500,
                _ => 200,
            };
            if request.audio.len() < minimum {
                return Err(SttError::TooShort);
            }
            if Instant::now() >= request.deadline {
                return Err(SttError::Timeout);
            }
            let input_format = match mime_type {
                "audio/wav" | "audio/x-wav" => "wav",
                "audio/mp3" | "audio/mpeg" => "mp3",
                "audio/ogg" => "ogg",
                "audio/mp4" => "mov",
                _ => "matroska",
            };
            let ffmpeg = self.ffmpeg().ok_or(SttError::Unavailable)?;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let loaded = if let Some(native) = &self.native {
                let engine = native.load(settings, request.deadline).await?;
                Some((native, engine))
            } else {
                None
            };
            // Keep the decoder on pipes with no inherited environment. Only the static
            // demuxer name varies. No caller-supplied operand reaches the child.
            let child = ChildSpec::new(ffmpeg, "/").args([
                "-nostdin",
                "-loglevel",
                "error",
                "-xerror",
                "-protocol_whitelist",
                "pipe",
                "-f",
                input_format,
                "-i",
                "pipe:0",
                "-map",
                "0:a:0",
                "-ac",
                "1",
                "-ar",
                "16000",
                "-f",
                "s16le",
                "pipe:1",
            ]);
            let spec = RunSpec {
                child,
                stdin: Some(request.audio.to_vec()),
                stdout: Capture::Head(MAX_PCM_BYTES),
                stderr: Capture::Head(0),
                leader_exit: LeaderExit::AwaitEof,
            };
            let outcome = run(spec, request.deadline, CancelSignal::new()).await;
            let pcm = decode_output(outcome, MAX_PCM_BYTES)?;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some((native, engine)) = loaded {
                return infer_pcm(&native.slot, pcm, request, move |samples, options| {
                    engine.transcribe(&samples, options)
                })
                .await;
            }
            drop(pcm);
            Err(SttError::Unavailable)
        })
    }
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
struct WhisperInferenceOptions {
    task: TranscriptionTask,
    language: Option<String>,
    prompt: Option<String>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    control: WhisperLoadControl,
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
async fn infer_pcm(
    slot: &Arc<Mutex<()>>,
    pcm: Vec<u8>,
    request: TranscribeRequest<'_>,
    infer: impl FnOnce(Vec<f32>, WhisperInferenceOptions) -> Result<Transcription, SttError>
    + Send
    + 'static,
) -> Result<Transcription, SttError> {
    let deadline = request.deadline.into();
    let cancellation = CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let control = WhisperLoadControl::new(deadline, cancellation);
    let options = WhisperInferenceOptions {
        task: request.task,
        language: request.language.map(str::to_owned),
        prompt: request.prompt.map(str::to_owned),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        control: control.clone(),
    };
    let result = tokio::time::timeout_at(deadline, async {
        let permit = Arc::clone(slot).lock_owned().await;
        control.check().map_err(|_| SttError::Timeout)?;
        let worker_control = control.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            worker_control.check().map_err(|_| SttError::Timeout)?;
            let samples = pcm
                .as_chunks::<2>()
                .0
                .iter()
                .map(|bytes| f32::from(i16::from_le_bytes(*bytes)) / 32768.0)
                .collect();
            drop(pcm);
            worker_control.check().map_err(|_| SttError::Timeout)?;
            infer(samples, options)
        })
        .await
        .map_err(|_| SttError::Failed)?
    })
    .await
    .map_err(|_| SttError::Timeout)?;
    control.check().map_err(|_| SttError::Timeout)?;
    result
}

fn decode_output(outcome: RunOutcome, byte_limit: usize) -> Result<Vec<u8>, SttError> {
    match outcome {
        RunOutcome::Exited {
            code: 0,
            capture,
            cleanup: Cleanup::Confirmed,
        } => {
            if capture.io.is_some() {
                return Err(SttError::Unavailable);
            }
            let size = capture.stdout.len();
            if size == 0
                || !size.is_multiple_of(PCM_SAMPLE_BYTES)
                || size > byte_limit
                || capture.stdout_total != size as u64
            {
                return Err(SttError::InvalidAudio);
            }
            Ok(capture.stdout)
        }
        RunOutcome::Exited {
            code: 1..,
            cleanup: Cleanup::Confirmed,
            ..
        } => Err(SttError::InvalidAudio),
        RunOutcome::TimedOut { .. } => Err(SttError::Timeout),
        _ => Err(SttError::Unavailable),
    }
}
