//! Cache-first resolution of pinned voice artifacts.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, ErrorKind, Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt as _, pin_mut, stream};
use gobby_core::files_home::FilesHomeError;
use gobby_core::files_home::held_folder::HeldFolder;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::artifact::{
    ArtifactRequest, PinnedArtifact, hold_artifact_cache, lookup, open_cache_artifact,
    open_owned_cache_artifact,
};
use super::artifact_client::{ArtifactBody, ArtifactClients};

const FETCH_RETRY_DELAY: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(crate) enum FetchState<T> {
    #[default]
    Idle,
    Running(AbortOnDropHandle<(Instant, io::Result<T>)>),
    FailedUntil(Instant),
}

impl<T: Send + 'static> FetchState<T> {
    pub(crate) async fn get_or_fetch(
        &mut self,
        fetch: impl Future<Output = io::Result<T>> + Send + 'static,
    ) -> io::Result<T> {
        if matches!(self, Self::FailedUntil(retry) if Instant::now() < *retry) {
            return Err(ErrorKind::WouldBlock.into());
        }
        if matches!(self, Self::Running(worker) if worker.is_finished()) {
            let result = self.finish().await;
            if !matches!(self, Self::FailedUntil(retry) if Instant::now() >= *retry) {
                return result;
            }
        }
        if !matches!(self, Self::Running(_)) {
            let worker = tokio::spawn(async move {
                let result = fetch.await;
                (Instant::now(), result)
            });
            *self = Self::Running(AbortOnDropHandle::new(worker));
        }
        self.finish().await
    }

    pub(crate) async fn cancel(&mut self) {
        if let Self::Running(mut worker) = std::mem::take(self) {
            worker.abort();
            let _ = (&mut worker).await;
        }
    }

    async fn finish(&mut self) -> io::Result<T> {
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

/// Bounds for a first-load download of a single pinned artifact.
/// Defaults to 4 GiB and 15 minutes per artifact.
#[derive(Clone, Copy)]
pub struct DownloadLimits {
    /// Maximum bytes to fetch or verify, even without a response Content-Length.
    pub max_bytes: u64,
    /// Total time for a pinned artifact request, transfer and verification.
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

/// Resolve both pinned artifacts under an existing private cache directory.
///
/// Unpinned model names return `None` before opening the cache or contacting upstream.
/// The loader receives verified, read-only files rewound to the start.
pub async fn load_pinned_whisper<T: Send + 'static>(
    cache_path: &Path,
    clients: &ArtifactClients,
    model: &str,
    limits: DownloadLimits,
    load: impl FnOnce(File, File) -> io::Result<T> + Send + 'static,
) -> io::Result<Option<T>> {
    let model_request = ArtifactRequest::Model(model);
    let Some(model) = lookup(model_request) else {
        return Ok(None);
    };
    let vad_request = ArtifactRequest::Vad;
    let vad = lookup(vad_request).ok_or(ErrorKind::InvalidData)?;
    let cache_path = cache_path.to_owned();
    let (model, vad) = resolve_whisper_pair(
        move || hold_artifact_cache(&cache_path),
        model,
        vad,
        limits,
        fetch_chunks(clients, model_request),
        fetch_chunks(clients, vad_request),
    )
    .await?;
    tokio::task::spawn_blocking(move || load(model, vad))
        .await?
        .map(Some)
}

pub(super) async fn resolve_whisper_pair<M, V>(
    open_cache: impl FnOnce() -> io::Result<HeldFolder> + Send + 'static,
    model: PinnedArtifact,
    vad: PinnedArtifact,
    limits: DownloadLimits,
    fetch_model: impl Future<Output = io::Result<M>>,
    fetch_vad: impl Future<Output = io::Result<V>>,
) -> io::Result<(File, File)>
where
    M: Stream<Item = io::Result<Bytes>>,
    V: Stream<Item = io::Result<Bytes>>,
{
    let cache = Arc::new(tokio::task::spawn_blocking(open_cache).await??);
    let model = resolve_artifact(Arc::clone(&cache), &model, limits, async || {
        fetch_model.await
    })
    .await?;
    let vad = resolve_artifact(cache, &vad, limits, async || fetch_vad.await).await?;
    Ok((model, vad))
}

pub(super) async fn fetch_chunks(
    clients: &ArtifactClients,
    request: ArtifactRequest<'_>,
) -> io::Result<impl Stream<Item = io::Result<Bytes>> + use<>> {
    Ok(body_chunks(clients.fetch(request).await?))
}

pub(crate) fn body_chunks(body: ArtifactBody) -> impl Stream<Item = io::Result<Bytes>> {
    stream::try_unfold(body, |mut body| async move {
        Ok(body.chunk().await?.map(|chunk| (chunk, body)))
    })
}

pub(super) async fn cached_whisper(
    cache_path: PathBuf,
    model: &PinnedArtifact,
    vad: &PinnedArtifact,
    limits: DownloadLimits,
) -> io::Result<(File, File)> {
    let deadline = artifact_deadline(limits)?;
    let (model_name, vad_name) = (model.filename, vad.filename);
    timeout_at(deadline, async {
        let (model_file, vad_file) = tokio::task::spawn_blocking(move || {
            let cache = hold_artifact_cache(&cache_path)?;
            Ok::<_, io::Error>((
                open_cache_artifact(&cache, model_name)?,
                open_cache_artifact(&cache, vad_name)?,
            ))
        })
        .await??;
        let model_file = verify_file(model_file, model, limits.max_bytes, None, deadline).await?;
        let vad_file = verify_file(vad_file, vad, limits.max_bytes, None, deadline).await?;
        Ok::<_, io::Error>((model_file, vad_file))
    })
    .await
    .map_err(|_| ErrorKind::TimedOut)?
}

fn artifact_deadline(limits: DownloadLimits) -> io::Result<Instant> {
    if limits.max_bytes == 0 || limits.timeout.is_zero() {
        return Err(ErrorKind::InvalidInput.into());
    }
    Instant::now()
        .checked_add(limits.timeout)
        .ok_or_else(|| ErrorKind::InvalidInput.into())
}

async fn resolve_artifact<S: Stream<Item = io::Result<Bytes>>>(
    cache: Arc<HeldFolder>,
    artifact: &PinnedArtifact,
    limits: DownloadLimits,
    fetch: impl AsyncFnOnce() -> io::Result<S>,
) -> io::Result<File> {
    resolve(&cache, artifact.filename, artifact, limits, None, fetch).await
}

#[cfg(unix)]
pub(crate) async fn resolve_sized_artifact<S: Stream<Item = io::Result<Bytes>>>(
    cache: &HeldFolder,
    leaf: &str,
    artifact: &PinnedArtifact,
    size: u64,
    fetch: impl AsyncFnOnce() -> io::Result<S>,
) -> io::Result<File> {
    let limits = DownloadLimits {
        max_bytes: size,
        ..DownloadLimits::default()
    };
    resolve(cache, leaf, artifact, limits, Some(size), fetch).await
}

#[cfg(unix)]
pub(crate) async fn verify_sized_artifact(
    file: File,
    artifact: &PinnedArtifact,
    size: u64,
) -> io::Result<File> {
    let deadline = artifact_deadline(DownloadLimits::default())?;
    timeout_at(
        deadline,
        verify_file(file, artifact, size, Some(size), deadline),
    )
    .await
    .map_err(|_| ErrorKind::TimedOut)?
}

async fn resolve<S: Stream<Item = io::Result<Bytes>>>(
    cache: &HeldFolder,
    leaf: &str,
    artifact: &PinnedArtifact,
    limits: DownloadLimits,
    size: Option<u64>,
    fetch: impl AsyncFnOnce() -> io::Result<S>,
) -> io::Result<File> {
    let deadline = artifact_deadline(limits)?;
    let open = if size.is_some() {
        open_owned_cache_artifact
    } else {
        open_cache_artifact
    };
    timeout_at(deadline, async {
        match open(cache, leaf) {
            Ok(file) => return verify_file(file, artifact, limits.max_bytes, size, deadline).await,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        let chunks = fetch().await?;
        let (staged, file) = StagedArtifact::create(cache)?;
        write_chunks(file, chunks, limits.max_bytes).await?;
        let file = open(cache, &staged.name)?;
        let verified = verify_file(file, artifact, limits.max_bytes, size, deadline).await?;
        if Instant::now() >= deadline {
            return Err(ErrorKind::TimedOut.into());
        }

        match staged.publish(leaf) {
            Ok(()) => Ok(verified),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                let winner = open(cache, leaf)?;
                verify_file(winner, artifact, limits.max_bytes, size, deadline).await
            }
            Err(error) => Err(error),
        }
    })
    .await
    .map_err(|_| ErrorKind::TimedOut)?
}

async fn write_chunks(
    file: File,
    chunks: impl Stream<Item = io::Result<Bytes>>,
    mut remaining: u64,
) -> io::Result<()> {
    let mut file = tokio::fs::File::from_std(file);
    pin_mut!(chunks);
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk?;
        consume_budget(&mut remaining, chunk.len())?;
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    file.sync_all().await
}

async fn verify_file(
    mut file: File,
    artifact: &PinnedArtifact,
    mut remaining: u64,
    size: Option<u64>,
    deadline: Instant,
) -> io::Result<File> {
    let cancel = CancellationToken::new();
    let _cancel_on_drop = cancel.clone().drop_guard();
    let expected_digest = artifact.sha256;
    tokio::task::spawn_blocking(move || {
        if let Some(size) = size {
            let metadata = file.metadata()?;
            if metadata.len() != size {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "artifact size mismatch",
                ));
            }
        }
        let mut digest = Sha256::new();
        let mut buffer = vec![0; 64 * 1024];
        loop {
            if cancel.is_cancelled() || Instant::now() >= deadline {
                return Err(ErrorKind::TimedOut.into());
            }
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            consume_budget(&mut remaining, count)?;
            digest.update(&buffer[..count]);
        }
        if size.is_some() && remaining != 0 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "artifact size mismatch",
            ));
        }
        if format!("{:x}", digest.finalize()) != expected_digest {
            let message = if size.is_some() {
                "artifact digest mismatch"
            } else {
                "Whisper artifact digest mismatch"
            };
            return Err(io::Error::new(ErrorKind::InvalidData, message));
        }
        file.rewind()?;
        if Instant::now() >= deadline {
            return Err(ErrorKind::TimedOut.into());
        }
        Ok(file)
    })
    .await?
}

fn consume_budget(remaining: &mut u64, count: usize) -> io::Result<()> {
    *remaining = remaining
        .checked_sub(u64::try_from(count).map_err(|_| ErrorKind::FileTooLarge)?)
        .ok_or(ErrorKind::FileTooLarge)?;
    Ok(())
}

struct StagedArtifact<'a> {
    cache: &'a HeldFolder,
    name: String,
    published: bool,
}

impl<'a> StagedArtifact<'a> {
    fn create(cache: &'a HeldFolder) -> io::Result<(Self, File)> {
        static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);

        for _ in 0..32 {
            let serial = NEXT_STAGE.fetch_add(1, Ordering::Relaxed);
            let name = format!(".whisper-stage-{}-{serial}", std::process::id());
            match cache.create(OsStr::new(&name)).map_err(folder_error) {
                Ok(file) => {
                    return Ok((
                        Self {
                            cache,
                            name,
                            published: false,
                        },
                        file,
                    ));
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(ErrorKind::AlreadyExists.into())
    }

    fn publish(mut self, filename: &str) -> io::Result<()> {
        self.cache
            .rename_new(OsStr::new(&self.name), OsStr::new(filename))
            .map_err(folder_error)?;
        self.published = true;
        Ok(())
    }
}

impl Drop for StagedArtifact<'_> {
    fn drop(&mut self) {
        if !self.published {
            let _ = self.cache.remove(OsStr::new(&self.name));
        }
    }
}

fn folder_error(error: FilesHomeError) -> io::Error {
    match error {
        FilesHomeError::Io(error) => error,
        FilesHomeError::Unsupported => io::Error::new(ErrorKind::Unsupported, error),
        error => io::Error::other(error),
    }
}

#[cfg(all(test, unix))]
mod tests;
