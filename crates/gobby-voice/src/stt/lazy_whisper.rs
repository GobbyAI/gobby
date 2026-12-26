//! Lazy initialization and shared, verified downloads for Whisper.

#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
use std::time::Duration;

#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
use bytes::Bytes;
#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
use futures_util::Stream;
#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
use gobby_core::files_home::FilesHomeError;
#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
use gobby_core::files_home::held_folder::HeldFolder;
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
use tokio_util::task::AbortOnDropHandle;

use super::artifact::{ArtifactRequest, PinnedArtifact, lookup};
#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
use super::artifact::{cache_folder_error, hold_artifact_cache};
#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
use super::artifact_resolver::resolve_whisper_pair;
use super::artifact_resolver::{DownloadLimits, cached_whisper};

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
    #[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
    fetch: Mutex<FetchState>,
}

#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
const FETCH_RETRY_DELAY: Duration = Duration::from_secs(1);

type FetchResult = io::Result<(File, File)>;

#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
#[derive(Default)]
enum FetchState {
    #[default]
    Idle,
    Running(AbortOnDropHandle<(Instant, FetchResult)>),
    FailedUntil(Instant),
}

#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
impl FetchState {
    async fn finish(&mut self) -> FetchResult {
        let Self::Running(worker) = self else {
            unreachable!("fetch worker was installed")
        };
        // Await by reference so a requester deadline leaves the worker in the slot.
        let (finished, result) = worker
            .await
            .unwrap_or_else(|error| (Instant::now(), Err(io::Error::other(error))));
        *self = if result.is_ok() {
            Self::Idle
        } else {
            Self::FailedUntil(finished + FETCH_RETRY_DELAY)
        };
        result
    }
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
            #[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
            fetch: Mutex::default(),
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
        self.initialize_from(
            deadline,
            || cached_whisper(self.cache_path.clone(), &self.model, &self.vad, self.limits),
            load,
        )
        .await
    }

    #[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
    async fn initialize_with_fetch<M, V>(
        &self,
        deadline: Instant,
        fetch_model: impl Future<Output = io::Result<M>> + Send + 'static,
        fetch_vad: impl Future<Output = io::Result<V>> + Send + 'static,
        load: impl FnOnce(File, File, WhisperLoadControl) -> io::Result<T> + Send + 'static,
    ) -> io::Result<Arc<T>>
    where
        M: Stream<Item = io::Result<Bytes>> + Send + 'static,
        V: Stream<Item = io::Result<Bytes>> + Send + 'static,
    {
        self.initialize_from(
            deadline,
            || async {
                let mut fetch = self.fetch.lock().await;
                if matches!(*fetch, FetchState::FailedUntil(retry) if Instant::now() < retry) {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                if matches!(&*fetch, FetchState::Running(worker) if worker.is_finished()) {
                    let result = fetch.finish().await;
                    if !matches!(*fetch, FetchState::FailedUntil(retry) if Instant::now() >= retry)
                    {
                        return result;
                    }
                }
                if !matches!(*fetch, FetchState::Running(_)) {
                    let path = self.cache_path.clone();
                    let model = self.model;
                    let vad = self.vad;
                    let limits = self.limits;
                    let worker = tokio::spawn(async move {
                        let result = resolve_whisper_pair(
                            move || hold_or_create_cache(&path),
                            model,
                            vad,
                            limits,
                            fetch_model,
                            fetch_vad,
                        )
                        .await;
                        (Instant::now(), result)
                    });
                    *fetch = FetchState::Running(AbortOnDropHandle::new(worker));
                }
                fetch.finish().await
            },
            load,
        )
        .await
    }

    async fn initialize_from(
        &self,
        deadline: Instant,
        resolve: impl AsyncFnOnce() -> FetchResult,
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
            control.check()?;
            let (model, vad) = resolve().await?;
            let worker_control = control.clone();
            let loaded = tokio::task::spawn_blocking(move || {
                worker_control.check()?;
                let engine = Arc::new(load(model, vad, worker_control)?);
                // Keep the initialization lock until the loader has exited, even
                // when the caller's deadline has elapsed.
                Ok::<_, io::Error>((initialized, engine))
            })
            .await?;
            control.check()?;
            let (mut initialized, engine) = loaded?;
            *initialized = Some(Arc::clone(&engine));
            Ok(engine)
        })
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
    }
}

#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
fn hold_or_create_cache(path: &std::path::Path) -> io::Result<HeldFolder> {
    open_cache(path, true)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn cache_permissions_reason(path: &std::path::Path) -> Option<&'static str> {
    match open_cache(path, false) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            Some("Whisper cache folder permissions are unsafe. Restrict access to the daemon user.")
        }
        _ => None,
    }
}

#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
fn open_cache(path: &std::path::Path, create: bool) -> io::Result<HeldFolder> {
    let Some(home) = path
        .parent()
        .filter(|parent| parent.ends_with("models") && path.ends_with("whisper"))
        .and_then(std::path::Path::parent)
    else {
        return hold_artifact_cache(path);
    };
    let home = hold_artifact_cache(home)?;
    let models = open_cache_child(&home, "models", HeldFolder::owned_folder, create)?;
    open_cache_child(&models, "whisper", HeldFolder::private_folder, create)
}

#[cfg(any(all(test, unix), target_os = "linux", target_os = "macos"))]
fn open_cache_child(
    parent: &HeldFolder,
    name: &str,
    open: fn(&HeldFolder, &OsStr) -> Result<HeldFolder, FilesHomeError>,
    create: bool,
) -> io::Result<HeldFolder> {
    let name = OsStr::new(name);
    match open(parent, name) {
        Err(FilesHomeError::Io(error)) if create && error.kind() == io::ErrorKind::NotFound => {
            match parent.create_private_folder(name) {
                Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                    open(parent, name)
                }
                result => result,
            }
        }
        result => result,
    }
    .map_err(cache_folder_error)
}
