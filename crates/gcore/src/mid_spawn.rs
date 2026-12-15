//! A child held after its fork and before its exec, for lock-release tests.

use std::io::{PipeWriter, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command};
use std::thread::JoinHandle;

use crate::durable_file::try_exclusive_lock;

/// A child held after its fork and before its exec, which therefore holds a copy of every
/// descriptor this process has open. [`MidSpawnChild::finish`] lets it exec `true` and reaps
/// it; a drop without `finish`, on an early return or an unwind, does the same.
///
/// The child holds its own copy of the go pipe's write end, so closing this process's copy
/// never wakes it: only the go byte does. Each teardown step is then finite: the byte is
/// buffered at once, the child reads it and execs, spawn returns once that exec lands, and the
/// reap waits only on `true`.
pub(crate) struct MidSpawnChild {
    go: Option<PipeWriter>,
    spawner: Option<JoinHandle<std::io::Result<Child>>>,
}

impl MidSpawnChild {
    /// Returns once the child has forked: its pre_exec has written the ready byte. The guard
    /// exists before that handshake, so a failed handshake still releases and reaps the child.
    pub(crate) fn start() -> anyhow::Result<Self> {
        let (mut ready_read, ready_write) = std::io::pipe()?;
        let (go_read, go) = std::io::pipe()?;
        let spawner = std::thread::spawn(move || {
            let (ready, go_fd) = (ready_write.as_raw_fd(), go_read.as_raw_fd());
            let mut command = Command::new("/usr/bin/true");
            // SAFETY: the closure only calls write and read, both async-signal-safe, on
            // descriptors this thread keeps open until spawn returns.
            unsafe {
                command.pre_exec(move || {
                    let byte = [1_u8];
                    libc::write(ready, byte.as_ptr().cast(), 1);
                    let mut go = [0_u8];
                    libc::read(go_fd, go.as_mut_ptr().cast(), 1);
                    Ok(())
                });
            }
            // A failed fork drops ready_write here, so the wait below sees EOF, never a hang.
            command.spawn()
        });
        let child = Self {
            go: Some(go),
            spawner: Some(spawner),
        };
        let mut byte = [0_u8];
        anyhow::ensure!(ready_read.read(&mut byte)? == 1, "the child never forked");
        Ok(child)
    }

    /// Lets the child exec and reaps it.
    pub(crate) fn finish(mut self) -> anyhow::Result<()> {
        self.release()
    }

    fn release(&mut self) -> anyhow::Result<()> {
        let (Some(mut go), Some(spawner)) = (self.go.take(), self.spawner.take()) else {
            return Ok(());
        };
        // A failed write means no child is reading (the fork failed); the join reports why.
        let sent = go.write_all(&[1]);
        drop(go);
        let spawned = spawner
            .join()
            .map_err(|_| anyhow::anyhow!("the spawner thread panicked"))?;
        let status = spawned?.wait()?;
        sent?;
        anyhow::ensure!(status.success(), "child exited with {status}");
        Ok(())
    }
}

impl Drop for MidSpawnChild {
    fn drop(&mut self) {
        // Teardown after an early return or an unwind; the test has its own failure to report.
        let _ = self.release();
    }
}

/// Dropping the helper without `finish` lets its child exec, so the child's copy of a lock
/// released only by its close (descriptors open close-on-exec) goes away with that exec.
#[test]
fn dropping_without_finish_lets_the_child_exec() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("held.lock");
    let held = std::fs::File::create(&path)?;
    anyhow::ensure!(try_exclusive_lock(&held)?, "the fresh lock was taken");
    let child = MidSpawnChild::start()?;
    drop(child);
    drop(held);
    assert!(
        lock_is_free(&path)?,
        "the dropped helper left its child parked with a copy of the lock"
    );
    Ok(())
}

/// Whether a fresh open of `path` takes the exclusive lock at once (`LOCK_EX | LOCK_NB`).
pub(crate) fn lock_is_free(path: &std::path::Path) -> anyhow::Result<bool> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    Ok(try_exclusive_lock(&file)?)
}
