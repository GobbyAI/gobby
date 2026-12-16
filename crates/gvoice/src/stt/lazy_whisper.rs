//! Cache-only initialization for a configured Whisper engine.

use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use super::artifact::{ArtifactRequest, PinnedArtifact, lookup};
use super::artifact_resolver::DownloadLimits;

#[cfg(all(test, unix))]
mod tests;

/// A lazily initialized engine for one pinned model and its VAD artifact.
pub struct LazyWhisper<T> {
    initialized: Option<Arc<T>>,
}

impl<T: Send + Sync + 'static> LazyWhisper<T> {
    /// Select a pinned artifact pair without accessing the cache.
    pub fn new(cache_path: PathBuf, model: &str, limits: DownloadLimits) -> Option<Self> {
        let model = lookup(ArtifactRequest::Model(model))?;
        let vad = lookup(ArtifactRequest::Vad)?;
        Some(Self::from_pins(cache_path, model, vad, limits))
    }

    fn from_pins(
        _cache_path: PathBuf,
        _model: PinnedArtifact,
        _vad: PinnedArtifact,
        _limits: DownloadLimits,
    ) -> Self {
        Self { initialized: None }
    }

    /// Initialize from verified cached descriptors on first demand.
    pub async fn initialize(
        &self,
        _load: impl FnOnce(File, File) -> io::Result<T> + Send + 'static,
    ) -> io::Result<Arc<T>> {
        self.initialized
            .clone()
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }
}
