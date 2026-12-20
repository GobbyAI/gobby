use gobby_core::route_family::BoxFut;
use tokio::time::Instant;

#[derive(Debug, thiserror::Error)]
#[error("voice transcription failed")]
pub struct TranscribeError;

/// Transcribes an admitted voice snapshot within the supplied deadline.
pub trait Transcriber: Send + Sync {
    fn available(&self) -> bool;

    fn transcribe<'a>(
        &'a self,
        bytes: &'a [u8],
        mime: &'a str,
        deadline: Instant,
    ) -> BoxFut<'a, Result<String, TranscribeError>>;
}
