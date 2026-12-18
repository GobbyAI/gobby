//! Dormant reply speech over the supervised local speech engine.

use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_core::voice::VoiceError;
use tokio::sync::Mutex;

use crate::attached::ReplySpeech;
use crate::local_engine::LocalEngine;

/// How one reply's speech ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpeechOutcome {
    /// Every sentence was spoken.
    Finished,
    /// A sentence failed; later sentences were skipped.
    Failed,
}

/// Receives one reply's audio in order, then exactly one outcome.
pub trait ReplyAudio: Send {
    /// One chunk of 16-bit little-endian PCM at `sample_rate`.
    fn audio(&mut self, sample_rate: u32, pcm: &[u8]);

    /// The reply's terminal outcome. Not called when the speech is dropped.
    fn finish(&mut self, outcome: SpeechOutcome);
}

/// The admitted reference voice and chunking for synthesis.
pub struct SpeechVoice {
    /// Admitted reference WAV path, sent only to the engine.
    pub reference_wav: String,
    /// Reference transcript, sent only to the engine.
    pub reference_text: String,
    /// Maximum characters per synthesized chunk.
    pub max_chunk_chars: usize,
}

/// Speech for one reply over a shared engine.
pub struct EngineSpeech {
    _engine: Arc<Mutex<LocalEngine>>,
    _voice: Arc<SpeechVoice>,
    _audio: Box<dyn ReplyAudio>,
}

impl EngineSpeech {
    /// Start speech for one reply. Call inside the Tokio runtime.
    pub fn new(
        engine: Arc<Mutex<LocalEngine>>,
        voice: Arc<SpeechVoice>,
        audio: Box<dyn ReplyAudio>,
    ) -> Self {
        Self {
            _engine: engine,
            _voice: voice,
            _audio: audio,
        }
    }
}

impl ReplySpeech for EngineSpeech {
    fn feed(&mut self, _text: &str) -> Result<(), VoiceError> {
        Ok(())
    }

    fn flush(&mut self) -> BoxFut<'_, Result<(), VoiceError>> {
        Box::pin(async { Ok(()) })
    }
}
