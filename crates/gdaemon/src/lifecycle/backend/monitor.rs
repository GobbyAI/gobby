//! Lease liveness through a supervised lifetime: the heartbeat's lock bound, the pulse that
//! owns the heartbeat in flight.
//!
//! This lives apart from `backend.rs` to keep that file under the 1,000-line ceiling.

#[cfg(unix)]
use super::shutdown_signal;
use super::{BackendSupervisor, SupervisorExit};
use crate::lease::standby::RECOVERY_TIMEOUT;
#[cfg(unix)]
use crate::lifecycle::shutdown_intent::ExitReadHold;
#[cfg(unix)]
use crate::lifecycle::stop::control::{CommittedStop, StopRequests};
#[cfg(unix)]
use crate::lifecycle::worker_handshake::RunnerMode;
use anyhow::Result;
use std::{future::Future, pin::Pin, pin::pin, time::Duration};
#[cfg(unix)]
use tokio::time::{Instant, sleep_until};
use tokio::{
    sync::watch,
    time::{Interval, MissedTickBehavior, interval},
};

/// Longest a supervised heartbeat waits for the lease lock. While a lifetime is open the only
/// other I/O done under that lock is the status probe's, bounded by `RECOVERY_TIMEOUT`; this is
/// that bound plus one production heartbeat interval, so one slow probe never costs a lifetime
/// and nothing longer is waited for. It is not `BackendConfig::lease_lock_limit`, the startup
/// budget of a lifetime that has admitted nothing.
pub const HEARTBEAT_LOCK_LIMIT: Duration = RECOVERY_TIMEOUT.saturating_add(Duration::from_secs(1));

impl BackendSupervisor {
    /// Holds the intent marker's read after each backend exit while `hold.held` is true.
    #[doc(hidden)]
    #[cfg(unix)]
    pub fn hold_exit_reads(&mut self, hold: ExitReadHold) {
        self.exit_read_hold = Some(hold);
    }

    /// One supervised heartbeat. It waits for the lease lock for at most
    /// [`HEARTBEAT_LOCK_LIMIT`]. Every error, a lease lock wait that fails at its bound
    /// included, publishes Lost before it is returned, so a `LeaseLost` exit never leaves
    /// the watch reading Active.
    async fn heartbeat(&self, transition: watch::Receiver<bool>) -> Result<()> {
        let Some(lease) = &self.lease else {
            return Ok(());
        };
        let limit = HEARTBEAT_LOCK_LIMIT.min(self.config.lease_lock_limit);
        let beaten = match self.lock_lease(lease, limit).await {
            Ok(mut guard) => guard.supervised_heartbeat(transition).await,
            Err(error) => Err(error),
        };
        if beaten.is_err()
            && let Some(loss) = &self.loss
        {
            loss.publish_unverified();
        }
        beaten
    }
}

type Beat<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

#[cfg(unix)]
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
    transition: watch::Sender<bool>,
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
            transition: watch::channel(false).0,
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
            self.beat = Some(Box::pin(
                self.supervisor.heartbeat(self.transition.subscribe()),
            ));
        }
        self.settle().await
    }

    /// The result of the heartbeat in flight, or of one started at once. Cancel-safe.
    #[cfg(unix)]
    pub(super) async fn now(&mut self) -> Result<()> {
        if self.beat.is_none() {
            self.beat = Some(Box::pin(
                self.supervisor.heartbeat(self.transition.subscribe()),
            ));
        }
        self.settle_for_transition().await
    }

    /// Use the original heartbeat answer window while a transition waits for this beat.
    pub(super) async fn settle_for_transition(&mut self) -> Result<()> {
        if self.beat.is_some() {
            self.transition.send_replace(true);
        }
        self.settle().await
    }

    /// Awaits the heartbeat in flight to its end; Ok when there is none. Cancel-safe.
    async fn settle(&mut self) -> Result<()> {
        let Some(beat) = self.beat.as_mut() else {
            return Ok(());
        };
        let beaten = beat.await;
        self.beat = None;
        self.transition.send_replace(false);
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
                        tracing::warn!(
                            target: "gobby.lifecycle",
                            class = %crate::lease::failure_class(&error),
                            "backend lease lost before release"
                        );
                        return work.await;
                    }
                }
            }
        }
    }

    #[cfg(unix)]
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

    #[cfg(unix)]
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

    #[cfg(unix)]
    async fn signal_without_worker<T>(&mut self, requests: &mut StopRequests) -> BetweenWorkers<T> {
        let supervisor = self.supervisor;
        if supervisor.mode == RunnerMode::Python {
            return BetweenWorkers::Exit(SupervisorExit::Stopped);
        }
        let stop = self.through(None, supervisor.signal_stop(requests)).await;
        self.run_stop_without_worker(stop, requests).await
    }

    #[cfg(unix)]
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

    /// Sleeps out a crash backoff while heartbeating. Returns the exit when a committed stop, a
    /// shutdown or a lost lease ends the wait first, and None when the delay has passed or a
    /// committed restart cut it short.
    #[cfg(unix)]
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

#[cfg(unix)]
fn lease_lost<T>(error: anyhow::Error) -> BetweenWorkers<T> {
    tracing::warn!(
        target: "gobby.lifecycle",
        class = %crate::lease::failure_class(&error),
        "backend lease lost"
    );
    BetweenWorkers::Exit(SupervisorExit::LeaseLost)
}

#[cfg(all(test, unix))]
#[test]
fn lost_heartbeat_warning_omits_internal_error_chain() -> anyhow::Result<()> {
    let log = tempfile::NamedTempFile::new()?;
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(log.reopen()?))
        .finish();
    let marker = "synthetic heartbeat driver detail";
    let source = std::io::Error::other(marker);
    let heartbeat = anyhow::Error::new(source).context("held connection heartbeat failed");

    let result = tracing::subscriber::with_default(subscriber, || lease_lost::<()>(heartbeat));

    assert!(matches!(
        result,
        BetweenWorkers::Exit(SupervisorExit::LeaseLost)
    ));
    let rendered = std::fs::read_to_string(log.path())?;
    assert!(rendered.contains("gobby.lifecycle") && rendered.contains("backend lease lost"));
    assert!(rendered.contains("I/O Other"));
    assert!(
        !rendered.contains(marker),
        "warning exposed the heartbeat source"
    );
    Ok(())
}
