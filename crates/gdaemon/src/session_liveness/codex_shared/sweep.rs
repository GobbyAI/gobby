//! One pass over the bound shared Codex seats of this machine.

use std::{future::Future, time::Duration};

use gobby_ingress::sessions::seat_search::Seat;
use gobby_terminals::native_seat::ProbeError;

use super::{CodexThreadSeatLookup, CodexThreadSeatSnapshot};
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
}

impl<W: Workers> Sweep<W> {
    pub(in crate::session_liveness) fn new(workers: W, _retry_delay: Duration) -> Self {
        Self { workers }
    }

    pub(in crate::session_liveness) async fn run(
        &mut self,
        _monitor: &Monitor,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    pub(in crate::session_liveness) async fn stop(&mut self) {}
}
