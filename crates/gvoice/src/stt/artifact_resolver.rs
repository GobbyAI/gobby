//! Cache-first resolution of pinned Whisper artifacts.

use std::fs::File;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::files_home::held_folder::HeldFolder;

use super::artifact_client::ArtifactClients;

/// Bounds for a first-load download of a single pinned artifact.
/// Defaults to 4 GiB and 15 minutes per artifact.
#[derive(Clone, Copy)]
pub struct DownloadLimits {
    /// Maximum bytes, including for a response without Content-Length.
    pub max_bytes: u64,
    /// Total time allowed for the request and transfer.
    pub timeout: Duration,
}

impl Default for DownloadLimits {
    fn default() -> Self {
        Self {
            // Accommodate the largest pinned model with room for format growth.
            max_bytes: 4 * 1024 * 1024 * 1024,
            // Leave time for the largest model on a roughly 40 Mbit/s link.
            timeout: Duration::from_secs(15 * 60),
        }
    }
}

/// Resolve both pinned artifacts and pass their verified files to the loader.
pub async fn load_pinned_whisper<T: Send + 'static>(
    _cache: Arc<HeldFolder>,
    _clients: &ArtifactClients,
    _model: &str,
    _limits: DownloadLimits,
    _load: impl FnOnce(File, File) -> io::Result<T> + Send + 'static,
) -> io::Result<Option<T>> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, unix))]
async fn resolve_artifact<S: futures_util::Stream<Item = io::Result<bytes::Bytes>>>(
    _cache: Arc<HeldFolder>,
    _artifact: &super::artifact::PinnedArtifact,
    _limits: DownloadLimits,
    _fetch: impl AsyncFnOnce() -> io::Result<S>,
) -> io::Result<File> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, unix))]
async fn load_pair<T: Send + 'static>(
    _model: impl Future<Output = io::Result<File>>,
    _vad: impl Future<Output = io::Result<File>>,
    _load: impl FnOnce(File, File) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, unix))]
mod tests;
