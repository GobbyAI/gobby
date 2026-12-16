//! Cache-only initialization for a configured Whisper engine.

use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::Mutex;
use tokio::time::Instant;

use super::artifact::{ArtifactRequest, PinnedArtifact, lookup};
use super::artifact_resolver::{DownloadLimits, load_cached_whisper};

#[cfg(all(test, unix))]
mod tests;

/// The request limit a blocking Whisper loader can check at safe stop points.
pub struct WhisperLoadControl {
    deadline: Instant,
}

impl WhisperLoadControl {
    /// Returns a timeout after the request deadline.
    pub fn check(&self) -> io::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }
}

/// A lazily initialized engine for one pinned model and its VAD artifact.
pub struct LazyWhisper<T> {
    cache_path: PathBuf,
    model: PinnedArtifact,
    vad: PinnedArtifact,
    limits: DownloadLimits,
    initialized: Arc<Mutex<Option<Arc<T>>>>,
}

impl<T: Send + Sync + 'static> LazyWhisper<T> {
    /// Select a pinned artifact pair without accessing the cache.
    pub fn new(cache_path: PathBuf, model: &str, limits: DownloadLimits) -> Option<Self> {
        let model = lookup(ArtifactRequest::Model(model))?;
        let vad = lookup(ArtifactRequest::Vad)?;
        Some(Self::from_pins(cache_path, model, vad, limits))
    }

    fn from_pins(
        cache_path: PathBuf,
        model: PinnedArtifact,
        vad: PinnedArtifact,
        limits: DownloadLimits,
    ) -> Self {
        Self {
            cache_path,
            model,
            vad,
            limits,
            initialized: Arc::new(Mutex::new(None)),
        }
    }

    /// Initialize from verified cached descriptors on first demand.
    ///
    /// A failed load leaves the engine vacant. Successful loads are reused for
    /// the lifetime of this instance.
    pub async fn initialize(
        &self,
        deadline: Instant,
        load: impl FnOnce(File, File, WhisperLoadControl) -> io::Result<T> + Send + 'static,
    ) -> io::Result<Arc<T>> {
        let mut initialized = Arc::clone(&self.initialized).lock_owned().await;
        if let Some(engine) = &*initialized {
            return Ok(Arc::clone(engine));
        }
        load_cached_whisper(
            self.cache_path.clone(),
            &self.model,
            &self.vad,
            self.limits,
            move |model, vad| {
                // The blocking loader owns the guard so caller cancellation after
                // verification cannot start a second load while this one finishes.
                let engine = Arc::new(load(model, vad, WhisperLoadControl { deadline })?);
                *initialized = Some(Arc::clone(&engine));
                Ok(engine)
            },
        )
        .await
    }
}
