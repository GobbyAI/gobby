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

## Dormant listener delivery

The Voice listener driver binds a verified WebSocket connection to the session resolved by the admission owner. A bind without a resolved session has no effect. Every successful bind issues a fresh generation. A reply takes its listener set at the start, so listeners that bind later receive only future replies. Stop, focus loss, and disconnect retire the affected generation.

The driver offers `tts_audio` metadata followed by binary PCM as one pair. The metadata carries `conversation_id`, `sample_rate`, `format`, and `chunk_index`, plus `session_id`, `reply_id`, and `subscription_generation`. A listener can have one outstanding pair. The writer checks that the receipt still names the pending pair before writing and acknowledges it after both writes. A receipt from an earlier generation or an earlier pair cannot clear the current pair.

If another pair is due before the previous pair is acknowledged, the driver retires that listener and emits one terminal outcome. The live adapter renders it as `tts_status` with the error `Speech listener fell behind`. Other listeners continue receiving audio. The driver emits at most one terminal outcome per listener for a reply. A transport write failure retires the affected listener.

Live binding requires the activation owner to resolve and admit the terminal target, carry the additive subscription fields, and deliver each pair in order through the WebSocket writer. The dormant fixture exercises these contracts without opening sockets or activating a route.
