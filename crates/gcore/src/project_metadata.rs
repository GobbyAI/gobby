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

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(test)]
mod tests;

/// The longest a guard waits for the sidecar lock, whatever budget the caller has left.
pub const MAX_LOCK_WAIT: Duration = Duration::from_secs(2);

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
    _private: (),
}

impl MetadataGuard {
    /// Reads project.json under the held lock: `Ok(None)` when it is absent.
    pub fn read(&self) -> Result<Option<Metadata>, MetadataRefusal> {
        unimplemented!("PROJ-1 red")
    }

    /// `<root>/.gobby/project.json`.
    pub fn metadata_path(&self) -> &Path {
        unimplemented!("PROJ-1 red")
    }

    /// `<root>/.gobby`.
    pub fn gobby_dir(&self) -> &Path {
        unimplemented!("PROJ-1 red")
    }
}

/// Takes the project's metadata guard within `remaining` (capped at [`MAX_LOCK_WAIT`]) and
/// checks the recovery directory under it. An absent `.gobby` is `Unreadable(NotFound)`.
pub fn lock(project_root: &Path, remaining: Duration) -> Result<MetadataGuard, MetadataRefusal> {
    let _ = (project_root, remaining);
    unimplemented!("PROJ-1 red")
}

/// Locks, reads and releases in one call. An absent `.gobby` is `Ok(None)` without locking.
pub fn read(project_root: &Path, remaining: Duration) -> Result<Option<Metadata>, MetadataRefusal> {
    let _ = (project_root, remaining);
    unimplemented!("PROJ-1 red")
}

/// The monotonic time source the lock poll waits on.
pub(crate) trait Clock {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration);
}

/// The instant a lock attempt that starts at `now` with `remaining` budget gives up.
pub(crate) fn lock_deadline(now: Instant, remaining: Duration) -> Instant {
    let _ = (now, remaining);
    unimplemented!("PROJ-1 red")
}

/// Polls `try_once` every 10 ms until it acquires or `deadline` passes; never tries after expiry.
pub(crate) fn poll_lock(
    deadline: Instant,
    clock: &impl Clock,
    try_once: impl FnMut() -> io::Result<bool>,
) -> Result<(), MetadataRefusal> {
    let _ = (deadline, clock, try_once);
    unimplemented!("PROJ-1 red")
}

/// Classifies the recovery directory's names: any entry but `.` and `..` is pending evidence.
pub(crate) fn classify_entries(
    entries: impl Iterator<Item = io::Result<OsString>>,
) -> Result<(), MetadataRefusal> {
    let _ = entries;
    unimplemented!("PROJ-1 red")
}
