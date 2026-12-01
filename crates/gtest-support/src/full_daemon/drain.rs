//! An orderly stop of a running full daemon that keeps its home, run database and gterm host, so
//! [`FullDaemon::relaunch`] can start again on them: SIGTERM to gdaemon alone, then a bounded wait
//! for its exit. The drain of its worker is gdaemon's own.

use std::process::ExitStatus;
use std::thread::sleep;
use std::time::{Duration, Instant};

use super::process::signal_pid;
use super::terminal_host::worker_of;
use super::{FullDaemon, FullDaemonError, POLL};

impl FullDaemon {
    /// The current worker: gdaemon's worker child while gdaemon runs. A replaced worker is found
    /// here, where [`FullDaemon::worker_pid`] still names the one recorded at readiness.
    pub fn current_worker_pid(&self) -> Option<u32> {
        self.child.as_ref()?;
        worker_of(self.daemon_pid)
    }

    /// Sends SIGTERM to gdaemon alone, as a service manager or `gobby stop`'s signal path does.
    /// gdaemon then drains its worker. Nothing is waited for.
    pub fn request_stop(&self) -> Result<(), FullDaemonError> {
        if self.child.is_none() {
            return Err(FullDaemonError::Io(
                "request_stop needs a running gdaemon".into(),
            ));
        }
        signal_pid(self.daemon_pid, true);
        Ok(())
    }

    /// Waits up to `ceiling` for gdaemon to exit on its own, after a stop it was asked for or one
    /// it took from its worker. On exit gdaemon is reaped and its watchdog stopped, and its status
    /// is returned; the home, the run database and the gterm host are kept for a relaunch.
    /// `None` means gdaemon still runs after `ceiling`.
    pub fn wait_exit(&mut self, ceiling: Duration) -> Result<Option<ExitStatus>, FullDaemonError> {
        let deadline = Instant::now() + ceiling;
        loop {
            let child = self
                .child
                .as_mut()
                .ok_or_else(|| FullDaemonError::Io("wait_exit needs a running gdaemon".into()))?;
            let polled = child
                .try_wait()
                .map_err(|error| FullDaemonError::Io(format!("poll gdaemon: {error}")))?;
            if let Some(status) = polled {
                self.child = None;
                if let Some(mut watch) = self.watch.take() {
                    watch.stop();
                }
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            sleep(POLL);
        }
    }
}
