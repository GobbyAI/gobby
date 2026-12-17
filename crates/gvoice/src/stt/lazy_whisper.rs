//! Cache-only initialization for a configured Whisper engine.

use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::Mutex;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use super::artifact::{ArtifactRequest, PinnedArtifact, lookup};
use super::artifact_resolver::{DownloadLimits, load_cached_whisper};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod native;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use native::NativeWhisper;

#[cfg(all(test, unix))]
mod tests;

/// Request state a blocking Whisper loader can check at safe stop points.
#[derive(Clone)]
pub struct WhisperLoadControl {
    deadline: Instant,
    cancellation: CancellationToken,
}

impl WhisperLoadControl {
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    pub(super) fn new(deadline: Instant, cancellation: CancellationToken) -> Self {
        Self {
            deadline,
            cancellation,
        }
    }

    /// Returns `TimedOut` at the deadline or `Interrupted` if the caller left earlier.
    pub fn check(&self) -> io::Result<()> {
        if Instant::now() >= self.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if self.cancellation.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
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
    /// Successful loads are reused for the lifetime of this instance. The deadline
    /// limits the caller's wait. The blocking loader must check its control to stop
    /// early, and retains exclusive initialization ownership until it returns.
    pub async fn initialize(
        &self,
        deadline: Instant,
        load: impl FnOnce(File, File, WhisperLoadControl) -> io::Result<T> + Send + 'static,
    ) -> io::Result<Arc<T>> {
        let cancellation = CancellationToken::new();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let control = WhisperLoadControl {
            deadline,
            cancellation,
        };
        control.check()?;
        timeout_at(deadline, async {
            let initialized = Arc::clone(&self.initialized).lock_owned().await;
            control.check()?;
            if let Some(engine) = &*initialized {
                return Ok(Arc::clone(engine));
            }
            let worker_control = control.clone();
            let loaded = load_cached_whisper(
                self.cache_path.clone(),
                &self.model,
                &self.vad,
                self.limits,
                move |model, vad| {
                    worker_control.check()?;
                    let engine = Arc::new(load(model, vad, worker_control)?);
                    // Return ownership with the result. Only a caller still waiting
                    // within its deadline can publish it.
                    Ok((initialized, engine))
                },
            )
            .await;
            control.check()?;
            let (mut initialized, engine) = loaded?;
            *initialized = Some(Arc::clone(&engine));
            Ok(engine)
        })
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
    }
}
