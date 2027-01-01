//! One pass over the bound shared Codex seats of this machine.

use std::{future::Future, time::Duration};

use gobby_ingress::sessions::{cli_claim::create_time_matches, seat_search::Seat};
use gobby_terminals::native_seat::ProbeError;

use super::{
    CodexThreadSeatLookup, CodexThreadSeatSnapshot, binding::bound_seats, observer::WorkerReaders,
    release_not_loaded, settle_lost_tui,
};
use crate::session_liveness::Monitor;

/// A fresh joined read, and whether the same connection reported the unload it shows.
pub(in crate::session_liveness) struct Observation {
    pub(in crate::session_liveness) lookup: CodexThreadSeatLookup,
    pub(in crate::session_liveness) release_confirmed: bool,
}

/// The single passive connection to one exact worker.
pub(in crate::session_liveness) trait ThreadReader:
    Send + Sync
{
    fn connected(&self) -> bool;
    /// Forget event evidence for threads outside `threads`.
    fn retain(&self, threads: &[&str]);
    fn observe(
        &self,
        seat: &CodexThreadSeatSnapshot,
    ) -> impl Future<Output = anyhow::Result<Observation>> + Send;
    /// Disconnect and wait for the reader's tasks.
    fn stop(self) -> impl Future<Output = ()> + Send;
}

/// The process facts and connections a sweep depends on.
pub(in crate::session_liveness) trait Workers: Sync {
    type Reader: ThreadReader;
    fn birth(&self, pid: u32) -> Result<f64, ProbeError>;
    fn attach(
        &self,
        seat: &CodexThreadSeatSnapshot,
        worker: Seat,
    ) -> impl Future<Output = anyhow::Result<Option<Self::Reader>>> + Send;
}

pub(in crate::session_liveness) struct Sweep<W: Workers> {
    workers: W,
    readers: WorkerReaders<W::Reader>,
    retry_delay: Duration,
}

impl<W: Workers> Sweep<W> {
    pub(in crate::session_liveness) fn new(workers: W, retry_delay: Duration) -> Self {
        Self {
            workers,
            readers: WorkerReaders::default(),
            retry_delay,
        }
    }

    pub(in crate::session_liveness) async fn run(
        &mut self,
        monitor: &Monitor,
    ) -> anyhow::Result<()> {
        let bound = bound_seats(&monitor.pool, monitor.machine_id).await?;
        // An unreadable worker keeps its reader, but the pass does not use it.
        let kept: Vec<Seat> = bound
            .iter()
            .map(|(worker, _)| *worker)
            .filter(|worker| match self.workers.birth(worker.pid) {
                Ok(birth) => create_time_matches(birth, worker.create_time),
                Err(ProbeError::Unreadable) => true,
                Err(ProbeError::Gone) => false,
            })
            .collect();
        for retired in self.readers.retain(&kept) {
            retired.stop().await;
        }
        for (worker, seats) in &bound {
            for seat in seats {
                if let Err(error) = self.check(monitor, *worker, seats, seat).await {
                    tracing::warn!(session_id = %seat.session_id, %error, "shared Codex seat check failed");
                }
            }
        }
        Ok(())
    }

    /// Stop every reader. A later pass attaches again.
    pub(in crate::session_liveness) async fn stop(&mut self) {
        for reader in self.readers.retain(&[]) {
            reader.stop().await;
        }
    }

    async fn check(
        &mut self,
        monitor: &Monitor,
        worker: Seat,
        siblings: &[CodexThreadSeatSnapshot],
        seat: &CodexThreadSeatSnapshot,
    ) -> anyhow::Result<()> {
        // The TUI's own process settles its end; the provider has no say in it.
        if settle_lost_tui(monitor, seat, self.workers.birth(seat.tui.pid)).await?
            || !self.runs(seat.tui)
            || !self.runs(worker)
        {
            return Ok(());
        }
        let workers = &self.workers;
        let Some(reader) = self
            .readers
            .reader(
                worker,
                self.retry_delay,
                ThreadReader::connected,
                async || workers.attach(seat, worker).await,
            )
            .await?
        else {
            return Ok(());
        };
        let threads: Vec<&str> = siblings.iter().map(|seat| &*seat.thread_id).collect();
        reader.retain(&threads);
        let observation = reader.observe(seat).await?;
        if observation.release_confirmed
            && let CodexThreadSeatLookup::Bound(current) = observation.lookup
        {
            release_not_loaded(monitor, &current, self.workers.birth(seat.tui.pid)).await?;
        }
        Ok(())
    }

    fn runs(&self, process: Seat) -> bool {
        self.workers
            .birth(process.pid)
            .is_ok_and(|birth| create_time_matches(birth, process.create_time))
    }
}
