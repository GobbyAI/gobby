//! The one project.json policy guard native readers use.
//!
//! A guard holds the exclusive `.gobby/.project.json.lock` sidecar flock that Python's
//! `exclusive_file_lock` takes, acquired within the caller's remaining budget capped at
//! [`MAX_LOCK_WAIT`], and refuses while `.gobby/.project-update-recovery/` holds any entry.
//! Under it, project.json reads back as the committed object, as absent metadata, or as one
//! distinct [`MetadataRefusal`], never as a default.
//!
//! Every call is synchronous: async callers run it under `spawn_blocking`. Take the guard before
//! any project row lock and never while holding one. A nested helper takes the held
//! `&MetadataGuard`; a second lock in the same process blocks on the first.
//!
//! `.gobby` is opened once without following a final symlink and held for the guard's
//! lifetime; the sidecar, project.json and the recovery directory are opened relative to it.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::durable_file::try_exclusive_lock;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

#[cfg(test)]
mod tests;

/// The longest a guard waits for the sidecar lock, whatever budget the caller has left.
pub const MAX_LOCK_WAIT: Duration = Duration::from_secs(2);

/// The interval between lock attempts, Python's `exclusive_file_lock` poll interval.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// A committed project.json object.
pub type Metadata = Map<String, Value>;

/// Why project metadata cannot be read; no variant stands for missing metadata or `{}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataRefusal {
    /// project.json does not parse as JSON.
    Malformed,
    /// project.json parses to something other than an object.
    NotObject,
    /// project.json or `.gobby` could not be opened or read.
    Unreadable(io::ErrorKind),
    /// project.json is a symlink, not a regular file, or has more than one link.
    MetadataInvalid,
    /// `.gobby` is a symlink or not a directory.
    DirectoryInvalid,
    /// The sidecar lock was not acquired within the budget.
    LockDeadline,
    /// The sidecar is unsafe to lock: a symlink, not a regular file, foreign or multiply linked.
    LockInvalid,
    /// The recovery directory holds evidence of an interrupted update.
    PendingRecovery,
    /// The recovery path is not an owner-only 0700 directory, or it cannot be listed.
    RecoveryInvalid,
}

/// The held sidecar lock of one project's `.gobby` directory, released when dropped.
#[derive(Debug)]
pub struct MetadataGuard {
    sidecar: File,
    dir: platform::Dir,
    gobby_dir: PathBuf,
    metadata_path: PathBuf,
}

impl MetadataGuard {
    /// Checks that this guard still holds the checkout's current metadata directory.
    #[cfg(unix)]
    pub fn is_current_in(&self, checkout: &File) -> Result<bool, MetadataRefusal> {
        platform::is_current_gobby(checkout, &self.dir)
    }

    /// Reads project.json under the held lock: `Ok(None)` when it is absent.
    pub fn read(&self) -> Result<Option<Metadata>, MetadataRefusal> {
        match platform::read_metadata(&self.dir)? {
            None => Ok(None),
            Some(bytes) => classify_bytes(&bytes).map(Some),
        }
    }

    /// Publish a marker if absent. Returns false when a marker already exists.
    #[cfg(unix)]
    pub fn publish(&self, metadata: &Metadata) -> io::Result<bool> {
        unix::store_metadata(&self.dir, metadata, unix::ExistingMarker::Keep)
    }

    /// The Windows guard currently supports reads only.
    #[cfg(windows)]
    pub fn publish(&self, _metadata: &Metadata) -> io::Result<bool> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Replace the marker. Validate the current marker under this guard before replacing it.
    #[cfg(unix)]
    pub fn replace(&self, metadata: &Metadata) -> io::Result<()> {
        unix::store_metadata(&self.dir, metadata, unix::ExistingMarker::Replace).map(|_| ())
    }

    /// The Windows guard currently supports reads only.
    #[cfg(windows)]
    pub fn replace(&self, _metadata: &Metadata) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Remove the marker. Verify ownership of the current marker under this guard first.
    #[cfg(unix)]
    pub fn remove(&self) -> io::Result<()> {
        unix::remove_metadata(&self.dir)
    }

    /// The Windows guard currently supports reads only.
    #[cfg(windows)]
    pub fn remove(&self) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// `<root>/.gobby/project.json`.
    pub fn metadata_path(&self) -> &Path {
        &self.metadata_path
    }

    /// `<root>/.gobby`.
    pub fn gobby_dir(&self) -> &Path {
        &self.gobby_dir
    }
}

impl Drop for MetadataGuard {
    fn drop(&mut self) {
        platform::release(&self.sidecar);
    }
}

/// Takes the project's metadata guard within `remaining` (capped at [`MAX_LOCK_WAIT`]) and
/// checks the recovery directory under it. An absent `.gobby` is `Unreadable(NotFound)`.
pub fn lock(project_root: &Path, remaining: Duration) -> Result<MetadataGuard, MetadataRefusal> {
    let deadline = lock_deadline(Instant::now(), remaining);
    match Opened::open(project_root)? {
        Opened::Absent => Err(MetadataRefusal::Unreadable(io::ErrorKind::NotFound)),
        Opened::Present(gobby_dir, dir) => lock_opened(gobby_dir, dir, deadline),
    }
}

/// Creates or opens `.gobby` beneath an already-validated checkout directory and locks it.
/// The path is retained for diagnostics. Directory access uses only the held checkout.
#[cfg(unix)]
pub fn lock_or_create_in(
    checkout: &File,
    project_root: &Path,
    remaining: Duration,
) -> Result<MetadataGuard, MetadataRefusal> {
    let deadline = lock_deadline(Instant::now(), remaining);
    let dir = platform::create_or_open_gobby(checkout)?;
    lock_opened(project_root.join(".gobby"), dir, deadline)
}

/// Locks the existing metadata directory relative to a held checkout.
#[cfg(unix)]
pub fn lock_in(
    checkout: &File,
    project_root: &Path,
    remaining: Duration,
) -> Result<MetadataGuard, MetadataRefusal> {
    let deadline = lock_deadline(Instant::now(), remaining);
    let dir = platform::open_writable_gobby_in(checkout)?;
    lock_opened(project_root.join(".gobby"), dir, deadline)
}

/// Locks, reads and releases in one call. An absent `.gobby` is `Ok(None)` without locking.
pub fn read(project_root: &Path, remaining: Duration) -> Result<Option<Metadata>, MetadataRefusal> {
    let deadline = lock_deadline(Instant::now(), remaining);
    match Opened::open(project_root)? {
        Opened::Absent => Ok(None),
        Opened::Present(gobby_dir, dir) => lock_opened(gobby_dir, dir, deadline)?.read(),
    }
}

/// `.gobby` as found: absent (only `ENOENT` on `.gobby` itself) or the admitted directory.
enum Opened {
    Absent,
    Present(PathBuf, platform::Dir),
}

impl Opened {
    fn open(project_root: &Path) -> Result<Self, MetadataRefusal> {
        let gobby_dir = project_root.join(".gobby");
        Ok(match platform::open_gobby(&gobby_dir)? {
            None => Self::Absent,
            Some(dir) => Self::Present(gobby_dir, dir),
        })
    }
}

/// Opens and validates the sidecar, polls its lock until `deadline`, then checks the
/// recovery directory under the held lock.
fn lock_opened(
    gobby_dir: PathBuf,
    dir: platform::Dir,
    deadline: Instant,
) -> Result<MetadataGuard, MetadataRefusal> {
    let sidecar = platform::open_sidecar(&dir)?;
    poll_lock(deadline, &SystemClock, || try_exclusive_lock(&sidecar))?;
    let guard = MetadataGuard {
        sidecar,
        dir,
        metadata_path: gobby_dir.join("project.json"),
        gobby_dir,
    };
    platform::check_recovery(&guard.dir)?;
    Ok(guard)
}

/// project.json's bytes as an object, or the parse refusal.
fn classify_bytes(bytes: &[u8]) -> Result<Metadata, MetadataRefusal> {
    match serde_json::from_slice::<Value>(bytes) {
        Err(_) => Err(MetadataRefusal::Malformed),
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(MetadataRefusal::NotObject),
    }
}

/// The monotonic time source the lock poll waits on.
pub(crate) trait Clock {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration);
}

/// The production clock: `Instant` and `thread::sleep`.
struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }
}

/// The instant a lock attempt that starts at `now` with `remaining` budget gives up.
pub(crate) fn lock_deadline(now: Instant, remaining: Duration) -> Instant {
    now + remaining.min(MAX_LOCK_WAIT)
}

/// Polls `try_once` every 10 ms until it acquires or `deadline` passes; never tries after expiry.
/// Contention and an interrupted attempt both count as one failed attempt; any other error is
/// `LockInvalid`.
pub(crate) fn poll_lock(
    deadline: Instant,
    clock: &impl Clock,
    mut try_once: impl FnMut() -> io::Result<bool>,
) -> Result<(), MetadataRefusal> {
    loop {
        match try_once() {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(MetadataRefusal::LockInvalid),
        }
        let now = clock.now();
        if now >= deadline {
            return Err(MetadataRefusal::LockDeadline);
        }
        clock.sleep(POLL_INTERVAL.min(deadline - now));
        if clock.now() >= deadline {
            return Err(MetadataRefusal::LockDeadline);
        }
    }
}

/// Classifies the recovery directory's names: any entry but `.` and `..` is pending evidence.
pub(crate) fn classify_entries(
    entries: impl Iterator<Item = io::Result<OsString>>,
) -> Result<(), MetadataRefusal> {
    for entry in entries {
        let name = entry.map_err(|_| MetadataRefusal::RecoveryInvalid)?;
        if name != "." && name != ".." {
            return Err(MetadataRefusal::PendingRecovery);
        }
    }
    Ok(())
}
