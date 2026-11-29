//! Lease liveness through a supervised lifetime: the heartbeat's lock bound, the pulse that
//! owns the heartbeat in flight, and lease-scoped work.
//!
//! This lives apart from `backend.rs` to keep that file under the 1,000-line ceiling.

use super::{BackendStatus, BackendSupervisor, SupervisorExit, shutdown_signal};
use crate::lease::standby::RECOVERY_TIMEOUT;
use crate::lifecycle::shutdown_intent::ExitReadHold;
use crate::lifecycle::stop::control::{CommittedStop, StopRequests};
use crate::lifecycle::worker_handshake::RunnerMode;
use anyhow::{Context, Result};
use std::{future::Future, pin::Pin, pin::pin, time::Duration};
use tokio::{
    sync::watch,
    time::{Instant, Interval, MissedTickBehavior, interval, sleep_until},
};

/// Longest a supervised heartbeat waits for the lease lock. While a lifetime is open the only
/// other I/O done under that lock is the status probe's, bounded by `RECOVERY_TIMEOUT`; this is
/// that bound plus one production heartbeat interval, so one slow probe never costs a lifetime
/// and nothing longer is waited for. It is not `BackendConfig::lease_lock_limit`, the startup
/// budget of a lifetime that has admitted nothing.
pub const HEARTBEAT_LOCK_LIMIT: Duration = RECOVERY_TIMEOUT.saturating_add(Duration::from_secs(1));

/// Work that runs only inside a verified lease lifetime.
pub trait LeaseScoped {
    /// Starts the work. Called once, under the lease lock, right after the lifetime's entry
    /// heartbeat verified the lease.
    fn admit(&mut self) -> Result<()>;
    /// Ends the work while the lease is still held (`exit` is None for an error).
    fn end(&mut self, exit: Option<SupervisorExit>) -> impl Future<Output = ()> + Send;
}

impl LeaseScoped for () {
    fn admit(&mut self) -> Result<()> {
        Ok(())
    }

    fn end(&mut self, _: Option<SupervisorExit>) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }
}

impl BackendSupervisor {
    /// Holds the intent marker's read after each backend exit while `hold.held` is true.
    #[doc(hidden)]
    pub fn hold_exit_reads(&mut self, hold: ExitReadHold) {
        self.exit_read_hold = Some(hold);
    }

    /// The supervisor for a start that runs no backend worker.
    pub fn without_child(mut self) -> Self {
        self.spawns = false;
        self
    }

    /// The lifetime of a supervisor without a child: it publishes `Stopped` once and then
    /// only heartbeats the lease until a committed stop, a shutdown or a lost lease ends it.
    pub(super) async fn hold_without_child(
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
                    // A childless lifetime has no worker to respawn, so a restart stops it too.
                    // The reservation stays held, so no later stop is admitted to an exiting
                    // supervisor.
                    let exit = self.stop_without_worker(stop, pulse).await;
                    return Ok(exit.unwrap_or(SupervisorExit::Stopped));
                }
                _ = shutdown_signal(shutdown) => return Ok(SupervisorExit::Stopped),
                beaten = pulse.next() => {
                    if let Err(error) = beaten {
                        tracing::warn!(target: "gobby.lifecycle", "backend lease lost: {error:#}");
                        return Ok(SupervisorExit::LeaseLost);
                    }
                }
            }
        }
    }

    /// One supervised heartbeat. It waits for the lease lock for at most
    /// [`HEARTBEAT_LOCK_LIMIT`]. Every error, a lease lock wait that fails at its bound
    /// included, publishes Lost before it is returned, so a `LeaseLost` exit never leaves
    /// the watch reading Active.
    pub(super) async fn heartbeat(&self) -> Result<()> {
        let Some(lease) = &self.lease else {
            return Ok(());
        };
        let limit = HEARTBEAT_LOCK_LIMIT.min(self.config.lease_lock_limit);
        let beaten = match self.lock_lease(lease, limit).await {
            Ok(mut guard) => guard.heartbeat().await,
            Err(error) => Err(error),
        };
        if beaten.is_err()
            && let Some(loss) = &self.loss
        {
            loss.publish();
        }
        beaten
    }
}

type Beat<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

pub(super) enum BetweenWorkers<T> {
    Done(T),
    Respawn,
    Exit(SupervisorExit),
}

/// The heartbeat of one supervised lifetime. At most one heartbeat is in flight, and it is
/// owned here, not by the select arm that polls it: an arm that loses its select drops only
/// its `next` or `now` wrapper, and the next call, in whatever phase follows, resumes the same
/// heartbeat. A heartbeat is dropped only when the lifetime's own future is.
///
/// A heartbeat in flight must never go unpolled. A heartbeat queued on the lease lock is handed
/// the lock as soon as it is free, polled or not, and then holds it until it is polled again;
/// meanwhile its own bounds do not run, every other user of that lock waits, and the watch reads
/// Active. So from `Pulse::new` to the last `settle`, every await of the supervised lifetime is
/// one of three kinds, and a new await must be made one of them:
/// - a method of this type, or a select with a `next` or `now` arm;
/// - a wait passed to `through`, never awaited bare, however short it looks: every wait that
///   can follow a select which another arm won (a reap, a marker read after an exit), and the
///   marker read after each heartbeat in the wait loop;
/// - a bare await directly after a call here returned the heartbeat's own result, with no
///   select between, so that none is in flight. There are four: the marker snapshot and the
///   spawn after `now`, and the two drains after a heartbeat error.
///
/// The first two kinds are safe by construction: the await itself polls the heartbeat. The
/// third is safe only by where it stands, and nothing here checks that. Before adding a bare
/// await, or a select ahead of one of those four, pass the wait to `through` instead.
pub(super) struct Pulse<'a> {
    supervisor: &'a BackendSupervisor,
    /// None for a zero interval, which `supervise` refuses before any heartbeat.
    ticks: Option<Interval>,
    beat: Option<Beat<'a>>,
}

impl<'a> Pulse<'a> {
    pub(super) fn new(supervisor: &'a BackendSupervisor) -> Self {
        let period = supervisor.config.heartbeat_interval;
        let ticks = (!period.is_zero()).then(|| {
            let mut ticks = interval(period);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            ticks
        });
        Self {
            supervisor,
            ticks,
            beat: None,
        }
    }

    /// The result of the heartbeat in flight, or of one started at the next tick. Cancel-safe:
    /// a tick that is not reached is not consumed, and the heartbeat is stored before its first
    /// poll and stays stored until it ends.
    pub(super) async fn next(&mut self) -> Result<()> {
        if self.beat.is_none() {
            match &mut self.ticks {
                Some(ticks) => {
                    ticks.tick().await;
                }
                None => std::future::pending::<()>().await,
            }
            self.beat = Some(Box::pin(self.supervisor.heartbeat()));
        }
        self.settle().await
    }

    /// The result of the heartbeat in flight, or of one started at once. Cancel-safe.
    pub(super) async fn now(&mut self) -> Result<()> {
        if self.beat.is_none() {
            self.beat = Some(Box::pin(self.supervisor.heartbeat()));
        }
        self.settle().await
    }

    /// Awaits the heartbeat in flight to its end; Ok when there is none. Cancel-safe.
    pub(super) async fn settle(&mut self) -> Result<()> {
        let Some(beat) = self.beat.as_mut() else {
            return Ok(());
        };
        let beaten = beat.await;
        self.beat = None;
        beaten
    }

    /// Runs `work` beside the heartbeat: the one in flight is polled to its end and the next
    /// starts at its tick. So a database session that ends during a worker drain, a reap, a
    /// marker read (after an exit, or in the wait loop) or the pre-release end publishes Lost
    /// at once and the fenced job host aborts its running job, and a heartbeat handed the
    /// lease lock during `work` gives it back. `work` is polled first and its output is
    /// returned as soon as it ends, whatever the heartbeat does. `exit` is the lifetime's exit
    /// so far (None for an error or while it is still running); a lease already lost is not
    /// monitored again, and no heartbeat is in flight then. A heartbeat error leaves `work` to
    /// run to its end unmonitored. A heartbeat still in flight when `work` ends stays in the
    /// pulse.
    pub(super) async fn through<T>(
        &mut self,
        exit: Option<SupervisorExit>,
        work: impl Future<Output = T>,
    ) -> T {
        if self.ticks.is_none()
            || self.supervisor.lease.is_none()
            || exit == Some(SupervisorExit::LeaseLost)
        {
            return work.await;
        }
        let mut work = pin!(work);
        loop {
            tokio::select! { biased;
                output = &mut work => return output,
                beaten = self.next() => {
                    if let Err(error) = beaten {
                        tracing::warn!(target: "gobby.lifecycle", "backend lease lost before release: {error:#}");
                        return work.await;
                    }
                }
            }
        }
    }

    /// Sleeps out a crash backoff while heartbeating. Returns the exit when a committed stop, a
    /// shutdown or a lost lease ends the wait first, and None when the delay has passed or a
    /// committed restart cut it short.
    pub(super) async fn prove_before_spawn(
        &mut self,
        shutdown: &mut watch::Receiver<bool>,
        requests: &mut StopRequests,
    ) -> BetweenWorkers<()> {
        let supervisor = self.supervisor;
        let stop = tokio::select! { biased;
            Some(stop) = requests.recv(), if supervisor.mode == RunnerMode::Rust => stop,
            _ = shutdown_signal(shutdown) => {
                return self.signal_without_worker(requests).await;
            }
            beaten = self.now() => return match beaten {
                Ok(()) => BetweenWorkers::Done(()),
                Err(error) => lease_lost(error),
            },
        };
        self.run_stop_without_worker(stop, requests).await
    }

    pub(super) async fn between_workers<T>(
        &mut self,
        shutdown: &mut watch::Receiver<bool>,
        requests: &mut StopRequests,
        work: impl Future<Output = T>,
    ) -> BetweenWorkers<T> {
        let supervisor = self.supervisor;
        let stop = {
            let mut work = pin!(work);
            loop {
                tokio::select! { biased;
                    Some(stop) = requests.recv(), if supervisor.mode == RunnerMode::Rust => break Some(stop),
                    _ = shutdown_signal(shutdown) => break None,
                    beaten = self.next() => {
                        if let Err(error) = beaten {
                            return lease_lost(error);
                        }
                    }
                    output = &mut work => return BetweenWorkers::Done(output),
                }
            }
        };
        match stop {
            Some(stop) => self.run_stop_without_worker(stop, requests).await,
            None => self.signal_without_worker(requests).await,
        }
    }

    async fn signal_without_worker<T>(&mut self, requests: &mut StopRequests) -> BetweenWorkers<T> {
        let supervisor = self.supervisor;
        if supervisor.mode == RunnerMode::Python {
            return BetweenWorkers::Exit(SupervisorExit::Stopped);
        }
        let stop = self.through(None, supervisor.signal_stop(requests)).await;
        self.run_stop_without_worker(stop, requests).await
    }

    async fn run_stop_without_worker<T>(
        &mut self,
        stop: CommittedStop,
        requests: &mut StopRequests,
    ) -> BetweenWorkers<T> {
        match self.supervisor.stop_without_worker(stop, self).await {
            Some(exit) => BetweenWorkers::Exit(exit),
            None => {
                requests.finish_generation();
                BetweenWorkers::Respawn
            }
        }
    }

    pub(super) async fn back_off(
        &mut self,
        delay: Duration,
        shutdown: &mut watch::Receiver<bool>,
        requests: &mut StopRequests,
    ) -> Option<SupervisorExit> {
        let sleep = sleep_until(Instant::now() + delay);
        match self.between_workers(shutdown, requests, sleep).await {
            BetweenWorkers::Exit(exit) => Some(exit),
            BetweenWorkers::Done(()) | BetweenWorkers::Respawn => None,
        }
    }
}

fn lease_lost<T>(error: anyhow::Error) -> BetweenWorkers<T> {
    tracing::warn!(target: "gobby.lifecycle", "backend lease lost: {error:#}");
    BetweenWorkers::Exit(SupervisorExit::LeaseLost)
}
