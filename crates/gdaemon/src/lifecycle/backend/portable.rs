//! Shared supervisor dispatch and bounded waits on the lease lock.

use super::{BackendStatus, BackendSupervisor, SupervisorExit, monitor::Pulse, shutdown_signal};
use crate::lease::{NamedGuard, NamedLock};
use crate::lifecycle::worker_handshake::RunnerMode;
use anyhow::{Context, Result, bail, ensure};
use std::time::Duration;
use tokio::{
    sync::watch,
    time::{Instant, timeout},
};

impl BackendSupervisor {
    /// The supervisor for a start that runs no backend worker.
    pub fn without_child(mut self) -> Self {
        self.spawns = false;
        self
    }

    pub(super) async fn supervise(
        &self,
        shutdown: &mut watch::Receiver<bool>,
        pulse: &mut Pulse<'_>,
    ) -> Result<SupervisorExit> {
        ensure!(
            !self.config.heartbeat_interval.is_zero(),
            "heartbeat interval must be positive"
        );
        ensure!(
            !self.config.report_interval.is_zero(),
            "report interval must be positive"
        );
        if !self.spawns {
            return self.hold_without_child(shutdown, pulse).await;
        }
        #[cfg(unix)]
        {
            self.supervise_worker(shutdown, pulse).await
        }
        #[cfg(windows)]
        {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "worker startup is unsupported on Windows",
            )
            .into())
        }
    }

    /// Publish `Stopped` and heartbeat the lease until a committed stop, shutdown or lease loss.
    async fn hold_without_child(
        &self,
        shutdown: &mut watch::Receiver<bool>,
        pulse: &mut Pulse<'_>,
    ) -> Result<SupervisorExit> {
        let mut requests = (self.stop_requests.try_lock())
            .context("another supervise loop holds the stop requests")?;
        self.state.send_replace(BackendStatus::Stopped);
        loop {
            tokio::select! { biased;
                Some(stop) = requests.recv(), if self.mode == RunnerMode::Rust => {
                    return Ok(self.end_without_worker(stop, pulse).await);
                }
                _ = shutdown_signal(shutdown) => return Ok(SupervisorExit::Stopped),
                beaten = pulse.next() => {
                    if let Err(error) = beaten {
                        tracing::warn!(target: "gobby.lifecycle", class = %crate::lease::failure_class(&error), "backend lease lost");
                        return Ok(SupervisorExit::LeaseLost);
                    }
                }
            }
        }
    }
}

/// Takes `lock` for the supervisor. While another task holds it, reports through `reporter` at
/// each `interval`, and gives up once `limit` has passed, naming the holder.
pub(super) async fn lock_reporting<'a, T>(
    lock: &'a NamedLock<T>,
    interval: Duration,
    limit: Duration,
    reporter: &(dyn Fn(&str) + Send + Sync),
) -> Result<NamedGuard<'a, T>> {
    let started = Instant::now();
    loop {
        let remaining = limit.saturating_sub(started.elapsed());
        if let Ok(guard) =
            timeout(interval.min(remaining), lock.lock_as("backend supervisor")).await
        {
            return Ok(guard);
        }
        // The attempt that ran out the remaining budget is the last one.
        if remaining <= interval {
            bail!(
                "backend supervisor gave up after {limit:?} waiting on the lease lock, held by {}",
                lock.holder()
            );
        }
        reporter(&format!(
            "backend supervisor waiting on the lease lock held by {}",
            lock.holder()
        ));
    }
}
