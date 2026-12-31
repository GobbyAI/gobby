//! The port every text-to-speech engine implements.

use std::path::PathBuf;

use bytes::Bytes;
use futures_util::stream::BoxStream;
use gobby_core::route_family::BoxFut;

use crate::crane::{CraneEngine, CraneSettings};
use crate::stt::artifact::PinnedArtifact;

mod local;
#[cfg(unix)]
mod model_cache;
mod model_pins;
#[cfg(all(test, unix))]
mod model_tests;
#[cfg(all(test, unix))]
mod reply_tests;
mod runtime;
pub(crate) mod shared;

pub use runtime::SpeechRuntime;
pub(crate) use runtime::{SpeechSettings, SpeechStatus};

/// Return the exact length and digest of a native speech model artifact.
#[cfg(feature = "local-tts")]
pub fn local_model_asset(filename: &str) -> Option<(usize, &'static str)> {
    let (pin, size) = model_pins::MODEL_PINS
        .iter()
        .find(|(pin, _)| pin.filename == filename)?;
    Some((usize::try_from(*size).ok()?, pin.sha256))
}

/// Mono signed 16-bit little-endian PCM and the sample rate it plays at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeechChunk {
    /// Whole samples only: an even byte count.
    pub pcm: Bytes,
    /// Samples per second.
    pub sample_rate: u32,
}

/// The chunks of one reply. Dropping the stream cancels that reply only.
pub type SpeechStream = BoxStream<'static, Result<SpeechChunk, EngineError>>;

/// A speech engine failure: a fixed class that carries no request, path, URL or provider text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EngineError {
    /// No engine is bound, or the configured engine cannot serve.
    #[error("speech engine unavailable")]
    Unavailable,
    /// The configured speech provider is unknown.
    #[error("unknown speech provider")]
    UnknownProvider,
    /// The managed executable is unavailable.
    #[error("Local speech engine is not provisioned")]
    LocalUnprovisioned,
    /// The selected local engine can download its missing artifacts on demand.
    #[error("local speech model is not cached")]
    LocalModelPending,
    /// Local speech artifacts could not be acquired or safely opened.
    #[error("local speech model is unavailable")]
    LocalModelUnavailable,
    /// The reference audio is not a readable, nonempty, complete WAV, or the reference text is empty.
    #[error("speech engine reference is invalid")]
    InvalidReference,
    /// The engine could not be reached, timed out, redirected or answered an error status.
    #[error("speech engine request failed")]
    Upstream,
    /// The engine's audio stream broke the PCM contract.
    #[error("speech engine stream is invalid")]
    InvalidStream,
}

/// A text-to-speech engine.
pub trait SpeechEngine: Send + Sync {
    /// Whether an on-demand engine has completed startup since its last warmup.
    fn started_on_demand(&self) -> bool {
        false
    }

    /// Checks the engine's inputs and readiness without synthesizing.
    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>>;
    /// Next shared readiness attempt, when the engine owns that retry schedule.
    fn readiness_retry_at(&self) -> Option<tokio::time::Instant> {
        None
    }
    /// Whether this selection has already passed its shared readiness check.
    fn has_ready_snapshot(&self) -> bool {
        false
    }
    /// Synthesizes `text` as a stream of PCM chunks.
    fn synthesize<'a>(&'a self, text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>>;
    /// Releases the engine's connections and cancels its live replies.
    fn unload(&self) -> BoxFut<'_, ()>;
    /// Closes an engine that has been replaced or whose owner is shutting down.
    fn close(&self) -> BoxFut<'_, ()> {
        self.unload()
    }
    /// Retires a cached model so the same selected engine can serve again.
    fn retire_idle(&self) -> BoxFut<'_, ()> {
        self.unload()
    }

    /// Cancels an optional retirement that has yet to claim an idle engine.
    fn retire_idle_with_cancel<'a>(
        &'a self,
        cancel: &'a tokio_util::sync::CancellationToken,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if !cancel.is_cancelled() {
                self.retire_idle().await;
            }
        })
    }
}

/// Trusted process and model paths supplied by the host for local speech.
#[derive(Clone)]
pub struct LocalSpeechPaths {
    /// Managed speech executable.
    pub executable: PathBuf,
    /// Directory of model files used by the executable.
    pub model_dir: PathBuf,
    watchdog: Option<PathBuf>,
    #[cfg(unix)]
    pins: &'static [(PinnedArtifact, u64)],
    #[cfg(all(test, unix))]
    test_download: Option<model_tests::DownloadSource>,
}

impl LocalSpeechPaths {
    /// Accepts explicit paths so callers can supply an isolated engine fixture.
    pub fn new(executable: PathBuf, model_dir: PathBuf) -> Self {
        Self::from_pins(executable, model_dir, model_pins::MODEL_PINS)
    }

    fn from_pins(
        executable: PathBuf,
        model_dir: PathBuf,
        pins: &'static [(PinnedArtifact, u64)],
    ) -> Self {
        #[cfg(not(unix))]
        let _ = pins;
        Self {
            executable,
            model_dir,
            watchdog: None,
            #[cfg(unix)]
            pins,
            #[cfg(all(test, unix))]
            test_download: None,
        }
    }

    /// Contains the child tree even if the daemon process exits unexpectedly.
    pub fn with_watchdog(mut self, watchdog: PathBuf) -> Self {
        self.watchdog = Some(watchdog);
        self
    }

    /// Selects speech with host-provided local engine paths.
    pub fn select(
        &self,
        provider: &str,
        crane: CraneSettings,
    ) -> Result<Box<dyn SpeechEngine>, EngineError> {
        if provider == "local" {
            if !self.provisioned() {
                return Err(EngineError::LocalUnprovisioned);
            }
            if crane.reference_text.trim().is_empty() {
                return Err(EngineError::InvalidReference);
            }
            return Ok(Box::new(local::LocalSpeech::new(
                self.clone(),
                crane.reference_audio,
                crane.reference_text,
            )));
        }
        select_speech_engine(provider, crane)
    }

    /// Checks whether the managed executable is installed and executable.
    pub fn provisioned(&self) -> bool {
        let Ok(executable) = self.executable.metadata() else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if executable.permissions().mode() & 0o111 == 0 {
                return false;
            }
        }
        executable.is_file()
    }
}

#[cfg(not(unix))]
impl LocalSpeechPaths {
    async fn prepare_model(&self, _download: bool) -> std::io::Result<bool> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Selects the configured speech engine without local installation paths.
pub fn select_speech_engine(
    provider: &str,
    crane: CraneSettings,
) -> Result<Box<dyn SpeechEngine>, EngineError> {
    match provider {
        "crane" => Ok(Box::new(CraneEngine::new(crane))),
        "local" => Err(EngineError::LocalUnprovisioned),
        _ => Err(EngineError::UnknownProvider),
    }
}
