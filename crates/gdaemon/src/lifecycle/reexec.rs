//! Re-executing gdaemon after a restart that has no worker to respawn.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;

/// The image a restart runs: this process's own path and arguments, read once at start, before a
/// promotion can replace the file.
#[derive(Clone, Debug)]
pub struct ReexecTarget {
    pub exe: PathBuf,
    pub args: Vec<OsString>,
}

impl ReexecTarget {
    pub fn capture() -> std::io::Result<Self> {
        let args = std::env::args_os().skip(1);
        #[cfg(windows)]
        let args = windows::without_after_pid(args);
        Ok(Self {
            exe: std::env::current_exe()?,
            args: args.collect(),
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.exe);
        command.args(&self.args);
        command
    }

    fn failed(&self, error: std::io::Error) -> anyhow::Error {
        anyhow::Error::new(error).context(format!("cannot re-execute {}", self.exe.display()))
    }
}

/// Runs `target` in this process's place, under the same pid. It returns only on failure.
#[cfg(unix)]
pub fn reexec_self(target: &ReexecTarget) -> anyhow::Error {
    use std::os::unix::process::CommandExt as _;
    target.failed(target.command().exec())
}

#[cfg(windows)]
pub use windows::{await_predecessor, reexec_self};

#[cfg(windows)]
mod windows {
    use std::ffi::OsString;
    use std::os::windows::process::CommandExt as _;
    use std::process::Stdio;
    use std::time::Duration;

    use super::ReexecTarget;

    const AFTER_PID: &str = "--after-pid";
    /// `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`.
    const DETACHED: u32 = 0x0000_0008 | 0x0000_0200;
    /// Python's `restart_after_exit` deadline (runner_windows_restart.py:32).
    const EXIT_WAIT: Duration = Duration::from_secs(30);

    /// The arguments of a successor, without the pid of the process it replaced.
    pub(super) fn without_after_pid(
        mut args: impl Iterator<Item = OsString>,
    ) -> impl Iterator<Item = OsString> {
        std::iter::from_fn(move || {
            let arg = args.next()?;
            if arg != AFTER_PID {
                return Some(arg);
            }
            args.next()?;
            args.next()
        })
    }

    /// Starts `target` detached with this process's pid, then exits. The successor's stdin is a
    /// pipe only this process holds, so its end is this process's exit.
    pub fn reexec_self(target: &ReexecTarget) -> anyhow::Error {
        let spawned = target
            .command()
            .args([AFTER_PID, &std::process::id().to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED)
            .spawn();
        match spawned {
            Ok(_successor) => std::process::exit(0),
            Err(error) => target.failed(error),
        }
    }

    /// Waits for the process `pid` that started this one to exit.
    pub fn await_predecessor(pid: u32) -> anyhow::Result<()> {
        let (ended, exit) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let read = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            let _ = ended.send(read);
        });
        match exit.recv_timeout(EXIT_WAIT) {
            Ok(_) => Ok(()),
            Err(_) => anyhow::bail!("gdaemon {pid} did not exit for its restart"),
        }
    }
}
