//! Speech-to-text engine contract for the Voice family.

use std::path::{Path, PathBuf};

use gobby_core::route_family::BoxFut;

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

    /// Decode the request audio and perform its requested speech-to-text task.
    fn transcribe<'a>(
        &'a self,
        request: TranscribeRequest<'a>,
    ) -> BoxFut<'a, Result<Transcription, SttError>>;
}

/// Construct the local Whisper engine from the daemon home and its startup PATH snapshot.
pub fn whisper_engine(
    _home: &Path,
    _search_path: &[PathBuf],
) -> Result<Box<dyn SttEngine>, SttError> {
    Err(SttError::Unavailable)
}
