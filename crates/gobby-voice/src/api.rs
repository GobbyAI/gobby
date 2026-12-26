//! Typed speech and transcription service for daemon consumers.

use std::sync::Arc;

use futures_util::TryStreamExt;
use futures_util::stream::BoxStream;

pub use crate::engine::SpeechChunk;
use crate::engine::{EngineError, SpeechEngine};
use crate::stt::{SttEngine, SttError, WhisperSettings};
pub use crate::stt::{TranscribeRequest, TranscriptSegment, Transcription, TranscriptionTask};

/// A sanitized failure from a speech or transcription request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VoiceError {
    /// The requested capability has no available engine.
    #[error("voice engine unavailable")]
    Unavailable,
    /// A typed transcription failure.
    #[error(transparent)]
    Transcription(SttError),
    /// A typed synthesis or PCM stream failure.
    #[error(transparent)]
    Speech(EngineError),
}

impl From<SttError> for VoiceError {
    fn from(error: SttError) -> Self {
        match error {
            SttError::Unavailable => Self::Unavailable,
            error => Self::Transcription(error),
        }
    }
}

impl From<EngineError> for VoiceError {
    fn from(error: EngineError) -> Self {
        match error {
            EngineError::Unavailable => Self::Unavailable,
            error => Self::Speech(error),
        }
    }
}

/// PCM for one synthesis request, in playback order. Dropping it cancels that request.
pub type VoiceSpeechStream = BoxStream<'static, Result<SpeechChunk, VoiceError>>;

/// Typed access to the engines supplied by a Voice consumer.
pub struct VoiceService {
    stt: Option<Arc<dyn SttEngine>>,
    speech: Option<Arc<dyn SpeechEngine>>,
}

impl VoiceService {
    /// Create a service with independent optional engines. Construction is inert.
    pub fn new(stt: Option<Arc<dyn SttEngine>>, speech: Option<Arc<dyn SpeechEngine>>) -> Self {
        Self { stt, speech }
    }

    /// Transcribe or translate encoded audio using the caller's request options.
    pub async fn transcribe(
        &self,
        request: TranscribeRequest<'_>,
    ) -> Result<Transcription, VoiceError> {
        let engine = self.stt.as_ref().ok_or(VoiceError::Unavailable)?;
        engine.transcribe(request).await.map_err(VoiceError::from)
    }

    pub(crate) async fn transcribe_configured(
        &self,
        request: TranscribeRequest<'_>,
        settings: WhisperSettings<'_>,
    ) -> Result<Transcription, VoiceError> {
        let engine = self.stt.as_ref().ok_or(VoiceError::Unavailable)?;
        engine
            .transcribe_configured(request, settings)
            .await
            .map_err(VoiceError::from)
    }

    pub(crate) async fn stt_cache_permissions_reason(&self) -> Option<&'static str> {
        let engine = Arc::clone(self.stt.as_ref()?);
        tokio::task::spawn_blocking(move || engine.cache_permissions_reason())
            .await
            .ok()
            .flatten()
    }

    /// Start one synthesis request and return its PCM stream.
    pub async fn synthesize_stream(&self, text: &str) -> Result<VoiceSpeechStream, VoiceError> {
        let engine = self.speech.as_ref().ok_or(VoiceError::Unavailable)?;
        let stream = engine.synthesize(text).await?;
        Ok(Box::pin(stream.map_err(VoiceError::from)))
    }
}
