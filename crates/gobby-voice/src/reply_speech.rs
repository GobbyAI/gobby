//! Dormant reply speech over the supervised local speech engine.

use std::sync::{Arc, Mutex as StdMutex, PoisonError};

use futures_util::StreamExt as _;
use gobby_core::protocol_text::sanitize_visible;
use gobby_core::route_family::BoxFut;
use gobby_core::voice::VoiceError;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;

use crate::attached::ReplySpeech;
use crate::engine::SpeechEngine;
use crate::local_engine::{LocalEngine, SpeakRequest};
use crate::text::{SentenceBuffer, normalize_tts_text};

/// Python's `SentenceBuffer` default minimum sentence length.
const MIN_SENTENCE_CHARS: usize = 4;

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
///
/// Sentences are spoken in order by one task while the reply streams. As in
/// Python, the sentence queue takes no cap (coordinator ruling d64d04ab): the
/// reply bounds it, and it is released at reply end, failure or drop. Each
/// sentence takes a fresh request ID from the shared engine. Dropping the
/// speech aborts that task, which drops any active engine reply, and retires
/// the sink: drop waits out a callback already running, and none follows.
pub struct EngineSpeech {
    sentences: SentenceBuffer,
    queue: Option<mpsc::UnboundedSender<String>>,
    worker: Option<JoinHandle<SpeechOutcome>>,
    audio: Sink,
}

/// The reply's sink, called only under its lock and emptied on drop.
type Sink = Arc<StdMutex<Option<Box<dyn ReplyAudio>>>>;

/// What turns one reply's sentences into audio.
enum Source {
    Supervised(Arc<Mutex<LocalEngine>>, Arc<SpeechVoice>),
    Selected(Arc<dyn SpeechEngine>),
}

impl EngineSpeech {
    /// Start speech for one reply. Call inside the Tokio runtime.
    pub fn new(
        engine: Arc<Mutex<LocalEngine>>,
        voice: Arc<SpeechVoice>,
        audio: Box<dyn ReplyAudio>,
    ) -> Self {
        let max_chunk_chars = voice.max_chunk_chars;
        Self::start(Source::Supervised(engine, voice), max_chunk_chars, audio)
    }

    /// Start speech for one reply over the selected engine, which holds its own
    /// reference voice. Call inside the Tokio runtime.
    pub fn with_engine(
        engine: Arc<dyn SpeechEngine>,
        max_chunk_chars: usize,
        audio: Box<dyn ReplyAudio>,
    ) -> Self {
        Self::start(Source::Selected(engine), max_chunk_chars, audio)
    }

    fn start(source: Source, max_chunk_chars: usize, audio: Box<dyn ReplyAudio>) -> Self {
        let (queue, sentences) = mpsc::unbounded_channel();
        let buffer = SentenceBuffer::new(MIN_SENTENCE_CHARS, max_chunk_chars);
        let audio: Sink = Arc::new(StdMutex::new(Some(audio)));
        let worker = tokio::spawn(speak_all(source, Arc::clone(&audio), sentences));
        Self {
            sentences: buffer,
            queue: Some(queue),
            worker: Some(worker),
            audio,
        }
    }
}

impl ReplySpeech for EngineSpeech {
    fn feed(&mut self, text: &str) -> Result<(), VoiceError> {
        let queue = self.queue.as_ref().ok_or_else(failed)?;
        for sentence in self.sentences.feed(text) {
            if let Some(sentence) = speakable(&sentence) {
                queue.send(sentence).map_err(|_| failed())?;
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> BoxFut<'_, Result<(), VoiceError>> {
        Box::pin(async {
            let queue = self.queue.take().ok_or_else(failed)?;
            for sentence in self.sentences.flush() {
                if let Some(sentence) = speakable(&sentence) {
                    queue.send(sentence).map_err(|_| failed())?;
                }
            }
            drop(queue);
            let worker = self.worker.as_mut().ok_or_else(failed)?;
            let outcome = worker.await.unwrap_or(SpeechOutcome::Failed);
            self.worker = None;
            match outcome {
                SpeechOutcome::Finished => Ok(()),
                SpeechOutcome::Failed => Err(failed()),
            }
        })
    }
}

impl Drop for EngineSpeech {
    fn drop(&mut self) {
        if let Some(worker) = &self.worker {
            worker.abort();
        }
        // An aborted task may be mid-poll on another thread; taking the sink
        // under its lock waits out that callback and refuses every later one.
        let retired = self
            .audio
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(retired);
    }
}

/// Call the sink unless the speech was dropped.
fn deliver(audio: &Sink, call: impl FnOnce(&mut dyn ReplyAudio)) {
    if let Some(sink) = audio
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
    {
        call(sink.as_mut());
    }
}

fn failed() -> VoiceError {
    VoiceError::Failed("speech".into())
}

/// Strip inline protocol tags, as Python does per sentence, and drop empties.
fn speakable(sentence: &str) -> Option<String> {
    let text = normalize_tts_text(sanitize_visible(sentence).trim());
    (!text.is_empty()).then_some(text)
}

async fn speak_all(
    source: Source,
    audio: Sink,
    mut sentences: mpsc::UnboundedReceiver<String>,
) -> SpeechOutcome {
    let mut outcome = SpeechOutcome::Finished;
    while let Some(text) = sentences.recv().await {
        if outcome == SpeechOutcome::Failed {
            continue;
        }
        let spoken = match &source {
            Source::Supervised(engine, voice) => speak(engine, voice, &audio, text).await,
            Source::Selected(engine) => synthesize(engine.as_ref(), &audio, &text).await,
        };
        if spoken.is_err() {
            outcome = SpeechOutcome::Failed;
            deliver(&audio, |sink| sink.finish(outcome));
        }
    }
    if outcome == SpeechOutcome::Finished {
        deliver(&audio, |sink| sink.finish(outcome));
    }
    outcome
}

async fn synthesize(engine: &dyn SpeechEngine, audio: &Sink, text: &str) -> Result<(), ()> {
    let mut chunks = engine.synthesize(text).await.map_err(drop)?;
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(drop)?;
        deliver(audio, |sink| sink.audio(chunk.sample_rate, &chunk.pcm));
    }
    Ok(())
}

async fn speak(
    engine: &Mutex<LocalEngine>,
    voice: &SpeechVoice,
    audio: &Sink,
    text: String,
) -> Result<(), ()> {
    let mut engine = engine.lock().await;
    let sample_rate = engine.sample_rate();
    let id = engine.next_id();
    let mut reply = engine
        .speak(SpeakRequest {
            id,
            text,
            reference_wav: voice.reference_wav.clone(),
            reference_text: voice.reference_text.clone(),
        })
        .await
        .map_err(drop)?;
    while let Some(chunk) = reply.next_chunk().await {
        let pcm = chunk.map_err(drop)?;
        deliver(audio, |sink| sink.audio(sample_rate, &pcm));
    }
    Ok(())
}
