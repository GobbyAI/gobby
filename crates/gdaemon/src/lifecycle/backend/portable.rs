//! Shared supervisor dispatch and bounded waits on the lease lock.

use super::{
    BackendStatus, BackendSupervisor, SupervisorExit, crash_delay, monitor::Pulse, shutdown_signal,
};
use crate::lease::{LeaseState, NamedGuard, NamedLock};
use crate::lifecycle::recovery::driver::NoWorkerRecoveryOutcome;
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::startup::progress::shared;
use anyhow::{Context, Result, bail, ensure};
use gobby_core::family::lifecycle::StartFailure;
use gobby_core::write_fence::WriteFence;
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
            // Keep the worker's combined run and drain state out of the serving lifetime's stack.
            Box::pin(self.supervise_worker(shutdown, pulse)).await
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
        let mut recovery = std::pin::pin!(self.recover_without_worker(shutdown.clone()));
        let mut recovering = true;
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
                result = &mut recovery, if recovering => {
                    recovering = false;
                    match result {
                        Ok(Some(outcome)) => {
                            if !super::shutdown_requested(shutdown) {
                                self.attach_no_worker_outcome(&outcome);
                            }
                            tracing::debug!(target: "gobby.lifecycle", ?outcome, "no-worker recovery finished");
                        }
                        Ok(None) => {}
                        Err(failure) => {
                            tracing::error!(target: "gobby.lifecycle", family = failure.family, "native recovery failed");
                            if failure.relaunch_could_clear {
                                bail!("native recovery failed for {}", failure.family);
                            }
                            self.refuse(failure.public_reason.map_or_else(
                                || format!("{} refused native recovery", failure.family),
                                |reason| reason.0,
                            ));
                            return Ok(SupervisorExit::Refused);
                        }
                    }
                }
            }
        }
    }

    pub(super) async fn recover_without_worker(
        &self,
        shutdown: watch::Receiver<bool>,
    ) -> std::result::Result<Option<NoWorkerRecoveryOutcome>, StartFailure> {
        let Some(driver) = self.recovery_driver() else {
            return Ok(None);
        };
        let epoch = self.fence.as_ref().map(WriteFence::epoch);
        let lease = self.loss.as_ref().map(crate::lease::LeaseLoss::watch);
        let stop = self.stop.exit_intent();
        let current = || {
            !*shutdown.borrow()
                && stop.borrow().is_none()
                && match (&lease, epoch) {
                    (Some(lease), Some(_)) => *lease.borrow() == LeaseState::Active,
                    (None, None) => self.lease.is_none(),
                    _ => false,
                }
        };
        let mut retries = 0u32;
        let mut retry_generation = None;
        while current() {
            let generation = retry_generation.unwrap_or_else(|| self.generations.next_generation());
            let Some(outcome) = driver
                .run_native_round(&**shared(), generation, epoch, current)
                .await?
            else {
                return Ok(None);
            };
            if !current() {
                return Ok(None);
            }
            if !outcome.retryable() {
                return Ok(Some(outcome));
            }
            if outcome.retrying_dream_only() {
                if retry_generation.is_none() {
                    self.attach_no_worker_outcome(&outcome);
                }
                retry_generation = Some(outcome.generation());
            }
            let delay = crash_delay(retries);
            retries = retries.saturating_add(1);
            tracing::warn!(target: "gobby.lifecycle", ?outcome, ?delay, "retrying native recovery");
            tokio::select! { biased;
                _ = leave_active(lease.clone()) => return Ok(None),
                _ = tokio::time::sleep(delay) => {}
            }
        }
        Ok(None)
    }
}

async fn leave_active(lease: Option<watch::Receiver<LeaseState>>) {
    if let Some(mut lease) = lease {
        let _ = lease.wait_for(|state| *state != LeaseState::Active).await;
    } else {
        std::future::pending().await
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
