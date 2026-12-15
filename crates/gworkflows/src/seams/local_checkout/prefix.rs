//! Bounded hub-local file prefixes (`shell_execution.py:79-95,212-264`).
//!
//! A read runs on its own worker, so an `open` blocked on a macOS privacy prompt cannot
//! hold the caller. A read still running at its deadline stays parked until it returns,
//! and no new read is admitted while two are parked. At most two reads run at once;
//! a read still waiting for a worker at its deadline never starts.

use super::probes::resolve_tool_path;
use std::fs::File;
use std::io::Read;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

pub(in crate::seams) type PrefixRead = Option<(PathBuf, Vec<u8>)>;

/// `SCRIPT_READ_TIMEOUT_SECONDS`.
pub(super) const PREFIX_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// `_SCRIPT_READ_WORKERS`.
const PREFIX_READ_WORKERS: usize = 2;

#[derive(Default)]
pub(super) struct PrefixReads {
    state: Arc<(Mutex<Admission>, Condvar)>,
}

#[derive(Default)]
struct Admission {
    running: usize,
    parked: usize,
}

impl PrefixReads {
    /// Run `read` on a worker and wait at most `timeout` for it.
    pub(super) fn read_with(
        &self,
        timeout: Duration,
        read: impl FnOnce() -> PrefixRead + Send + 'static,
    ) -> PrefixRead {
        let deadline = Instant::now() + timeout;
        let (lock, worker_free) = &*self.state;
        let mut admission = lock_admission(lock);
        if admission.parked >= PREFIX_READ_WORKERS {
            return None;
        }
        while admission.running >= PREFIX_READ_WORKERS {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            admission = worker_free
                .wait_timeout(admission, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
        // A worker freed at or after the deadline is too late: expired queued work never starts.
        if Instant::now() >= deadline {
            return None;
        }
        admission.running += 1;
        drop(admission);

        let parked = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::sync_channel(1);
        let state = Arc::clone(&self.state);
        let worker_parked = Arc::clone(&parked);
        let spawned = thread::Builder::new()
            .name("gobby-hook-script-read".into())
            .spawn(move || {
                let _release = WorkerRelease {
                    state,
                    parked: worker_parked,
                };
                // Sent before the release runs, a panic included: a released worker always
                // leaves its result in the channel, so the caller never parks a finished read.
                let result = panic::catch_unwind(AssertUnwindSafe(read)).unwrap_or(None);
                let _ = sender.send(result);
            });
        if spawned.is_err() {
            lock_admission(lock).running -= 1;
            worker_free.notify_one();
            return None;
        }

        match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(result) => result,
            Err(RecvTimeoutError::Disconnected) => None,
            Err(RecvTimeoutError::Timeout) => {
                let mut admission = lock_admission(lock);
                // The worker sends, then releases under this lock, so it has either finished
                // (and its result is waiting) or will see the parked mark. A result that
                // arrived after the deadline is discarded, as `future.result` raises.
                match receiver.try_recv() {
                    Ok(_) => None,
                    Err(_) => {
                        parked.store(true, Ordering::Relaxed);
                        admission.parked += 1;
                        None
                    }
                }
            }
        }
    }
}

struct WorkerRelease {
    state: Arc<(Mutex<Admission>, Condvar)>,
    parked: Arc<AtomicBool>,
}

impl Drop for WorkerRelease {
    fn drop(&mut self) {
        let (lock, worker_free) = &*self.state;
        let mut admission = lock_admission(lock);
        admission.running -= 1;
        // The parked mark is only written under this lock.
        if self.parked.load(Ordering::Relaxed) {
            admission.parked -= 1;
        }
        worker_free.notify_one();
    }
}

fn lock_admission(lock: &Mutex<Admission>) -> MutexGuard<'_, Admission> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `_read_prefix`: resolve `word`, then read at most `limit` bytes of a regular file.
pub(super) fn read_prefix_now(word: &str, base: Option<&Path>, limit: usize) -> PrefixRead {
    // A link that loops or cannot be read gives no prefix, as an unreadable file does.
    let path = resolve_tool_path(word, base).ok().flatten()?;
    if !path.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(&path)
        .ok()?
        .take(u64::try_from(limit).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)
        .ok()?;
    Some((path, bytes))
}

#[cfg(test)]
#[path = "prefix/tests.rs"]
mod tests;
