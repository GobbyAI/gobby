//! File mechanics shared by hook spool drains: listing, identity-checked reads,
//! private drain claims, the pass lock, unlink and quarantine.
//!
//! `boundary` callbacks mark the I/O points where a test may race a producer
//! replacement; production passes a no-op.
use anyhow::Result;
#[cfg(unix)]
use anyhow::{Context, bail};
use gobby_core::durable_file::FileLock;
use serde_json::Value;
#[cfg(unix)]
use serde_json::json;
#[cfg(unix)]
use std::{
    fs::OpenOptions,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    time::SystemTime,
};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(unix)]
pub(crate) const MAX_ENVELOPE_BYTES: u64 = 16 * 1024 * 1024;

pub(crate) fn directory(path: &Path) -> io::Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
    match fs::read_dir(path) {
        Ok(entries) => Ok(Some(entries).into_iter().flatten()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None.into_iter().flatten()),
        Err(error) => Err(error),
    }
}

/// A marker guard that holds once the spool file at `path` is gone.
pub(crate) fn spool_gone(path: &Path) -> impl FnOnce() -> io::Result<bool> + Send + 'static {
    let path = path.to_owned();
    move || match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Ok(_) => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
pub(crate) fn hook_paths(inbox: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in directory(inbox)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && entry.path().extension().is_some_and(|ext| ext == "json")
        {
            paths.push((entry.metadata()?.modified()?, entry.path()));
        }
    }
    paths.sort();
    Ok(paths.into_iter().map(|(_, path)| path).collect())
}

#[cfg(windows)]
pub(crate) fn hook_paths(_inbox: &Path) -> io::Result<Vec<PathBuf>> {
    Err(unsupported_spool())
}

#[derive(Clone)]
pub(crate) struct SpoolIdentity {
    // Keep the inode alive so an atomic replacement cannot reuse its identity.
    #[cfg(unix)]
    file: Arc<File>,
    // A cancelled async pass must not let recovery steal a blocking worker's claim.
    pub(crate) _drain_lock: Option<Arc<FileLock>>,
}

impl SpoolIdentity {
    #[cfg(unix)]
    pub(crate) fn matches(&self, path: &Path) -> io::Result<bool> {
        let original = self.file.metadata()?;
        match fs::symlink_metadata(path) {
            Ok(current) => Ok(current.is_file()
                && current.dev() == original.dev()
                && current.ino() == original.ino()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    #[cfg(windows)]
    pub(crate) fn matches(&self, _path: &Path) -> io::Result<bool> {
        Err(unsupported_spool())
    }

    pub(crate) async fn is_current(&self, path: &Path) -> Result<bool> {
        let identity = self.clone();
        let path = path.to_owned();
        Ok(tokio::task::spawn_blocking(move || identity.matches(&path)).await??)
    }
}

pub(crate) fn read_envelope(path: &Path) -> Result<(Value, f64, SpoolIdentity)> {
    let (bytes, age, identity) = read_bytes(path)?;
    Ok((serde_json::from_slice(&bytes)?, age, identity))
}

/// The file's bytes, age and identity, before any parse, so a caller can quarantine
/// exactly the file it could not parse.
#[cfg(unix)]
pub(crate) fn read_bytes(path: &Path) -> Result<(Vec<u8>, f64, SpoolIdentity)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_ENVELOPE_BYTES {
        bail!("invalid spool file size/type");
    }
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_ENVELOPE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ENVELOPE_BYTES {
        bail!("spool envelope exceeds size limit");
    }
    let age = SystemTime::now()
        .duration_since(metadata.modified()?)
        .unwrap_or_default()
        .as_secs_f64();
    Ok((
        bytes,
        age,
        SpoolIdentity {
            file: Arc::new(file),
            _drain_lock: None,
        },
    ))
}

#[cfg(windows)]
pub(crate) fn read_bytes(_path: &Path) -> Result<(Vec<u8>, f64, SpoolIdentity)> {
    Err(unsupported_spool().into())
}

pub(crate) fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) async fn unlink(
    path: &Path,
    identity: &SpoolIdentity,
    boundary: fn(&Path, &'static str),
) -> Result<bool> {
    let path = path.to_owned();
    let identity = identity.clone();
    Ok(tokio::task::spawn_blocking(move || {
        let Some(claim) = DrainClaim::take(&path, &identity)? else {
            return Ok(false);
        };
        boundary(&path, "unlink");
        remove_if_present(&claim.path)?;
        File::open(
            claim
                .path
                .parent()
                .ok_or_else(|| io::Error::other("claim has no parent"))?,
        )?
        .sync_all()?;
        Ok::<_, io::Error>(true)
    })
    .await??)
}

#[cfg(unix)]
pub(crate) async fn quarantine(
    path: &Path,
    reason: &'static str,
    identity: &SpoolIdentity,
    boundary: fn(&Path, &'static str),
) -> Result<bool> {
    let path = path.to_owned();
    let identity = identity.clone();
    tokio::task::spawn_blocking(move || {
        let Some(claim) = DrainClaim::take(&path, &identity)? else {
            return Ok(false);
        };
        let directory = path
            .parent()
            .context("spool has no parent")?
            .join("quarantine");
        fs::create_dir_all(&directory)?;
        let stem = format!(
            "{}-{}",
            path.file_stem().unwrap_or_default().to_string_lossy(),
            uuid::Uuid::new_v4()
        );
        let payload = format!("{stem}.json");
        let meta = directory.join(format!("{payload}.meta.json"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&meta)?;
        file.write_all(&serde_json::to_vec(&json!({
            "reason": reason,
            "quarantined_at": chrono::Utc::now().to_rfc3339(),
        }))?)?;
        file.sync_all()?;
        boundary(&path, "quarantine");
        fs::rename(&claim.path, directory.join(payload))?;
        File::open(&directory)?.sync_all()?;
        File::open(claim.path.parent().context("claim has no parent")?)?.sync_all()?;
        Ok::<_, anyhow::Error>(true)
    })
    .await?
}

#[cfg(windows)]
pub(crate) async fn quarantine(
    _path: &Path,
    _reason: &'static str,
    _identity: &SpoolIdentity,
    _boundary: fn(&Path, &'static str),
) -> Result<bool> {
    Err(unsupported_spool().into())
}

#[cfg(unix)]
const DRAIN_CLAIMS: &str = ".drain-claims";

/// A private pathname that producers never replace. Drop retains unsent data.
pub(crate) struct DrainClaim {
    #[cfg(unix)]
    original: PathBuf,
    pub(crate) path: PathBuf,
}

impl DrainClaim {
    #[cfg(unix)]
    pub(crate) fn take(original: &Path, identity: &SpoolIdentity) -> io::Result<Option<Self>> {
        let directory = original
            .parent()
            .ok_or_else(|| io::Error::other("spool has no parent"))?
            .join(DRAIN_CLAIMS);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
        let name = original
            .file_name()
            .ok_or_else(|| io::Error::other("spool has no filename"))?;
        let path = directory.join(format!(
            "{}.{}",
            uuid::Uuid::new_v4(),
            name.to_string_lossy()
        ));
        match fs::rename(original, &path) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let claim = Self {
            original: original.to_owned(),
            path,
        };
        File::open(&directory)?.sync_all()?;
        File::open(
            original
                .parent()
                .ok_or_else(|| io::Error::other("spool has no parent"))?,
        )?
        .sync_all()?;
        // Open the renamed file, then compare both descriptors with fstat.
        let claimed = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&claim.path)?;
        let (captured, expected) = (claimed.metadata()?, identity.file.metadata()?);
        if !captured.is_file()
            || captured.dev() != expected.dev()
            || captured.ino() != expected.ino()
        {
            claim.restore()?;
            return Ok(None);
        }
        Ok(Some(claim))
    }

    #[cfg(windows)]
    pub(crate) fn take(_original: &Path, _identity: &SpoolIdentity) -> io::Result<Option<Self>> {
        Err(unsupported_spool())
    }

    #[cfg(unix)]
    fn restore(&self) -> io::Result<()> {
        // link is an atomic no-replace publication. A newer producer wins.
        match fs::hard_link(&self.path, &self.original) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let (original, private) = (
                    fs::symlink_metadata(&self.original)?,
                    fs::symlink_metadata(&self.path)?,
                );
                if original.dev() != private.dev() || original.ino() != private.ino() {
                    return Ok(());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        File::open(
            self.original
                .parent()
                .ok_or_else(|| io::Error::other("spool has no parent"))?,
        )?
        .sync_all()?;
        fs::remove_file(&self.path)?;
        File::open(
            self.path
                .parent()
                .ok_or_else(|| io::Error::other("claim has no parent"))?,
        )?
        .sync_all()
    }
}

#[cfg(unix)]
impl Drop for DrainClaim {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            tracing::warn!(
                target: "gobby.hooks",
                "node hook drain retaining claim {}: {error}",
                self.path.display()
            );
        }
    }
}

/// Takes the pass lock without blocking, then restores claims a crashed pass left.
#[cfg(unix)]
pub(crate) fn prepare_drain(inbox: &Path) -> io::Result<Option<FileLock>> {
    fs::create_dir_all(inbox)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(inbox.join(".drain.lock"))?;
    // SAFETY: the owned descriptor remains open for the entire drain pass.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::WouldBlock {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let lock = FileLock::from_locked(lock);
    for entry in directory(&inbox.join(DRAIN_CLAIMS))? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some((owner, original)) = name.to_str().and_then(|name| name.split_once('.')) else {
            continue;
        };
        if uuid::Uuid::parse_str(owner).is_err() || !original.ends_with(".json") {
            continue;
        }
        let claim = DrainClaim {
            original: inbox.join(original),
            path: entry.path(),
        };
        claim.restore()?;
    }
    Ok(Some(lock))
}

#[cfg(windows)]
pub(crate) fn prepare_drain(_inbox: &Path) -> io::Result<Option<FileLock>> {
    Err(unsupported_spool())
}

pub(crate) fn require_drain_provider() -> io::Result<()> {
    if cfg!(windows) {
        return Err(unsupported_spool());
    }
    Ok(())
}

fn unsupported_spool() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "hook spool drain requires POSIX file ownership and locking",
    )
}
