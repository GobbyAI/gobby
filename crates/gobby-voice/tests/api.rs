use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use gobby_core::route_family::BoxFut;
use gobby_voice::VoiceService;
use gobby_voice::api::{
    SpeechChunk, TranscribeRequest, TranscriptSegment, Transcription, TranscriptionTask, VoiceError,
};
use gobby_voice::engine::{EngineError, SpeechEngine, SpeechStream};
use gobby_voice::stt::{SttEngine, SttError};

fn request() -> TranscribeRequest<'static> {
    TranscribeRequest {
        audio: b"encoded fixture",
        mime_type: "audio/ogg",
        task: TranscriptionTask::Translate,
        language: Some("fr"),
        prompt: Some("prompt fixture"),
        deadline: Instant::now() + Duration::from_secs(10),
    }
}

struct FixtureStt(Result<(), SttError>);

impl SttEngine for FixtureStt {
    fn is_available(&self) -> bool {
        panic!("transcription should delegate without an extra readiness probe");
    }

    fn transcribe<'a>(
        &'a self,
        request: TranscribeRequest<'a>,
    ) -> BoxFut<'a, Result<Transcription, SttError>> {
        Box::pin(async move {
            self.0?;
            assert_eq!(request.audio, b"encoded fixture");
            assert_eq!(request.mime_type, "audio/ogg");
            assert_eq!(request.language, Some("fr"));
            assert_eq!(request.prompt, Some("prompt fixture"));
            assert!(request.deadline > Instant::now());
            Ok(Transcription {
                text: "hello".into(),
                segments: vec![TranscriptSegment {
                    text: "hello".into(),
                    start: Some(0.25),
                    end: Some(1.5),
                }],
                language: request.language.map(str::to_owned),
                task: request.task,
            })
        })
    }
}

struct FixtureSpeech {
    frames: Vec<Result<SpeechChunk, EngineError>>,
    drops: Arc<AtomicUsize>,
}

struct FixtureReply {
    frames: std::vec::IntoIter<Result<SpeechChunk, EngineError>>,
    drops: Arc<AtomicUsize>,
}

impl Stream for FixtureReply {
    type Item = Result<SpeechChunk, EngineError>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.frames.next())
    }
}

impl Drop for FixtureReply {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::Relaxed);
    }
}

impl SpeechEngine for FixtureSpeech {
    fn ready(&self) -> BoxFut<'_, Result<(), EngineError>> {
        panic!("synthesis should delegate without an extra readiness probe");
    }

    fn synthesize<'a>(&'a self, text: &'a str) -> BoxFut<'a, Result<SpeechStream, EngineError>> {
        Box::pin(async move {
            assert_eq!(text, "speech fixture");
            let reply: SpeechStream = Box::pin(FixtureReply {
                frames: self.frames.clone().into_iter(),
                drops: Arc::clone(&self.drops),
            });
            Ok(reply)
        })
    }

    fn unload(&self) -> BoxFut<'_, ()> {
        panic!("dropping a reply must never unload the shared engine");
    }
}

fn pcm(bytes: &'static [u8]) -> SpeechChunk {
    SpeechChunk {
        pcm: Bytes::from_static(bytes),
        sample_rate: 24_000,
    }
}

#[tokio::test]
async fn transcribes_through_the_typed_service() {
    let service = VoiceService::new(Some(Arc::new(FixtureStt(Ok(())))), None);
    let result = service
        .transcribe(request())
        .await
        .expect("bound STT engine");
    assert_eq!(result.text, "hello");
    assert_eq!(result.segments[0].text, "hello");
    assert_eq!(result.segments[0].start, Some(0.25));
    assert_eq!(result.segments[0].end, Some(1.5));
    assert_eq!(result.language.as_deref(), Some("fr"));
    assert_eq!(result.task, TranscriptionTask::Translate);
}

#[tokio::test]
async fn streams_pcm_and_cancels_only_the_dropped_reply() {
    let drops = Arc::new(AtomicUsize::new(0));
    let first = pcm(&[1, 0, 2, 0]);
    let second = pcm(&[3, 0]);
    let service = VoiceService::new(
        None,
        Some(Arc::new(FixtureSpeech {
            frames: vec![Ok(first.clone()), Ok(second.clone())],
            drops: Arc::clone(&drops),
        })),
    );
    let mut left = service
        .synthesize_stream("speech fixture")
        .await
        .expect("first bound speech reply");
    let mut right = service
        .synthesize_stream("speech fixture")
        .await
        .expect("second bound speech reply");
    assert_eq!(left.next().await, Some(Ok(first.clone())));
    drop(left);
    assert_eq!(drops.load(Ordering::Relaxed), 1);
    assert_eq!(right.next().await, Some(Ok(first)));
    assert_eq!(right.next().await, Some(Ok(second)));
    assert_eq!(right.next().await, None);
}

#[tokio::test]
async fn preserves_typed_engine_and_stream_failures() {
    let service = VoiceService::new(
        Some(Arc::new(FixtureStt(Err(SttError::Timeout)))),
        Some(Arc::new(FixtureSpeech {
            frames: vec![Err(EngineError::InvalidStream)],
            drops: Arc::new(AtomicUsize::new(0)),
        })),
    );
    assert_eq!(
        service.transcribe(request()).await,
        Err(VoiceError::Transcription(SttError::Timeout))
    );
    let mut stream = service
        .synthesize_stream("speech fixture")
        .await
        .expect("stream before first PCM frame");
    assert_eq!(
        stream.next().await,
        Some(Err(VoiceError::Speech(EngineError::InvalidStream)))
    );
}

#[tokio::test]
async fn unbound_capabilities_are_unavailable() {
    let service = VoiceService::new(None, None);
    assert_eq!(
        service.transcribe(request()).await,
        Err(VoiceError::Unavailable)
    );
    assert!(matches!(
        service.synthesize_stream("speech fixture").await,
        Err(VoiceError::Unavailable)
    ));
}
