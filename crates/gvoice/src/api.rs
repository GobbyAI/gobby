//! Typed speech and transcription service for daemon consumers.

use std::sync::Arc;

use futures_util::stream::BoxStream;

pub use crate::engine::SpeechChunk;
use crate::engine::{EngineError, SpeechEngine};
use crate::stt::{SttEngine, SttError};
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

/// PCM for one synthesis request, in playback order.
pub type VoiceSpeechStream = BoxStream<'static, Result<SpeechChunk, VoiceError>>;

/// Typed access to the engines supplied by a Voice consumer.
pub struct VoiceService {
    _private: (),
}

impl VoiceService {
    /// Create a service with independent optional transcription and speech engines.
    pub fn new(_stt: Option<Arc<dyn SttEngine>>, _speech: Option<Arc<dyn SpeechEngine>>) -> Self {
        Self { _private: () }
    }

    /// Transcribe or translate encoded audio using the caller's request options.
    pub async fn transcribe(
        &self,
        _request: TranscribeRequest<'_>,
    ) -> Result<Transcription, VoiceError> {
        Err(VoiceError::Unavailable)
    }

    /// Start one synthesis request and return its PCM stream.
    pub async fn synthesize_stream(&self, _text: &str) -> Result<VoiceSpeechStream, VoiceError> {
        Err(VoiceError::Unavailable)
    }
}
