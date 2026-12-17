# Native Voice service

`gobby_voice::VoiceService` is an in-process API for daemon consumers such as COMMS-2. The consumer supplies engines and owns request admission, attachment handling, and delivery. Construction stores the bindings for use on demand.

## Rust API

```rust
pub fn new(stt: Option<Arc<dyn SttEngine>>, speech: Option<Arc<dyn SpeechEngine>>) -> VoiceService;
pub async fn transcribe(&self, request: TranscribeRequest<'_>) -> Result<Transcription, VoiceError>;
pub async fn synthesize_stream(&self, text: &str) -> Result<VoiceSpeechStream, VoiceError>;
```

`gobby_voice::api` exports `TranscribeRequest`, `Transcription`, `TranscriptSegment`, `TranscriptionTask`, `SpeechChunk`, `VoiceSpeechStream`, and the service `VoiceError`. `gobby_voice::stt::SttEngine` and `gobby_voice::engine::SpeechEngine` remain the engine ports.

Transcription takes encoded audio, its media type, a transcription or translation task, optional language and prompt hints, and the caller's deadline. It returns the engine's text, ordered segments with optional offsets, language, and performed task.

Synthesis returns an ordered stream of `Result<SpeechChunk, VoiceError>`. A chunk carries whole mono signed 16-bit little-endian PCM samples and the sample rate. End of stream marks completion. Dropping one stream cancels that engine reply and leaves other replies available.

An absent or unavailable engine returns `VoiceError::Unavailable`. Other STT failures appear as `VoiceError::Transcription`. Synthesis failures and PCM stream errors appear as `VoiceError::Speech`. These errors carry fixed messages. Consumers use the typed variants when choosing how to handle failures.
