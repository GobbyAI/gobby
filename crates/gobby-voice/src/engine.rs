//! The port every text-to-speech engine implements.

use std::path::PathBuf;

use bytes::Bytes;
use futures_util::stream::BoxStream;
use gobby_core::route_family::BoxFut;

use crate::crane::{CraneEngine, CraneSettings};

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
    /// Checks the engine's inputs and readiness without synthesizing.
    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>>;
    /// Synthesizes `text` as a stream of PCM chunks.
    fn synthesize<'a>(&'a self, text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>>;
    /// Releases the engine's connections and cancels its live replies.
    fn unload(&self) -> BoxFut<'_, ()>;
}

/// Trusted process and model paths supplied by the host for local speech.
pub struct LocalSpeechPaths {
    /// Managed speech executable.
    pub executable: PathBuf,
    /// Directory of model files used by the executable.
    pub model_dir: PathBuf,
}

impl LocalSpeechPaths {
    /// Accepts explicit paths so callers can supply an isolated engine fixture.
    pub fn new(executable: PathBuf, model_dir: PathBuf) -> Self {
        Self {
            executable,
            model_dir,
        }
    }

    /// Selects speech with host-provided local engine paths.
    pub fn select(
        &self,
        provider: &str,
        crane: CraneSettings,
    ) -> Result<Box<dyn SpeechEngine>, EngineError> {
        select_speech_engine(provider, crane)
    }
}

/// Selects the configured speech engine. Only `crane` is currently registered.
pub fn select_speech_engine(
    provider: &str,
    crane: CraneSettings,
) -> Result<Box<dyn SpeechEngine>, EngineError> {
    match provider {
        "crane" => Ok(Box::new(CraneEngine::new(crane))),
        _ => Err(EngineError::UnknownProvider),
    }
}
