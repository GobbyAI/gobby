use std::io;
use std::sync::Arc;

use tokio::time::Instant;

use super::LazyWhisper;

/// The dormant native Whisper model and voice activity detector.
#[derive(Debug)]
pub struct NativeWhisper;

impl LazyWhisper<NativeWhisper> {
    /// Initialize native Whisper from the confined, verified local cache.
    pub async fn initialize_native(
        &self,
        _deadline: Instant,
        _use_gpu: bool,
    ) -> io::Result<Arc<NativeWhisper>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
pub(super) fn descriptor_path(_file: &std::fs::File) -> String {
    String::new()
}

#[cfg(test)]
pub(super) fn load_model(_path: &str, _use_gpu: bool) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
pub(super) fn load_vad(_path: &str, _use_gpu: bool) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
