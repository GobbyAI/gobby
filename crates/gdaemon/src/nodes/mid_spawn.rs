//! A child held after its fork and before its exec, for lock-release tests.

use std::io::{PipeWriter, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command};
use std::thread::JoinHandle;

use gobby_core::durable_file::try_exclusive_lock;

/// A child held after its fork and before its exec, which therefore holds a copy of every
/// descriptor this process has open. [`MidSpawnChild::finish`] lets it exec `true`.
pub(crate) struct MidSpawnChild {
    go: PipeWriter,
    spawner: JoinHandle<std::io::Result<Child>>,
}

impl MidSpawnChild {
    /// Returns once the child has forked: its pre_exec has written the ready byte.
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
        let mut byte = [0_u8];
        anyhow::ensure!(ready_read.read(&mut byte)? == 1, "the child never forked");
        Ok(Self { go, spawner })
    }

    /// Lets the child exec and reaps it.
    pub(crate) fn finish(mut self) -> anyhow::Result<()> {
        self.go.write_all(&[1])?;
        let status = self.spawner.join().expect("spawner thread")?.wait()?;
        anyhow::ensure!(status.success(), "child exited with {status}");
        Ok(())
    }
}

/// Whether a fresh open of `path` takes the exclusive lock at once (`LOCK_EX | LOCK_NB`).
pub(crate) fn lock_is_free(path: &std::path::Path) -> anyhow::Result<bool> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    Ok(try_exclusive_lock(&file)?)
}
