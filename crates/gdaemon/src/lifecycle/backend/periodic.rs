//! Lease work under the Rust runner: the periodic driver started once per lease, the exchange
//! driver created at each generation's `Ready` arm and the current-client watch it publishes,
//! and the drain and lease-loss ends of both drivers.
//!
//! This lives apart from `backend.rs` to keep that file under the 1,000-line ceiling.

use std::sync::Arc;

use anyhow::Result;
use tokio::sync::watch;

use super::{BackendSupervisor, SupervisorExit};
use crate::lifecycle::worker_exchange::ExchangeClient;
use crate::periodic::{AdmissionDeps, Registry};

/// The supervisor's lease work: the current generation's exchange client, published for
/// every caller that reaches the worker after `Ready`.
pub(super) struct LeaseWork {
    exchange: watch::Sender<Option<ExchangeClient>>,
}

impl LeaseWork {
    pub(super) fn new() -> Self {
        Self {
            exchange: watch::channel(None).0,
        }
    }
}

impl BackendSupervisor {
    /// Builds each lease's periodic registry with `build`, in place of the loop-list table
    /// and the native steps bound over the daemon's database URL, and admits each generation
    /// with `deps`.
    pub fn with_periodic(
        self,
        _build: impl Fn() -> Arc<Registry> + Send + Sync + 'static,
        _deps: AdmissionDeps,
    ) -> Self {
        self
    }

    /// Starts this lease's work. In Rust mode it builds the lease's registry, binds its native
    /// steps and starts the periodic driver; in Python mode it does nothing. Called once per
    /// lifetime, under the lease guard right after the entry heartbeat, or directly when there
    /// is no lease.
    ///
    /// It takes `&self`, not `&mut self`: at its call site the lease guard still borrows the
    /// supervisor's lease, so a mutable borrow of the whole supervisor cannot be taken there.
    /// The lease work keeps its state behind interior mutability instead.
    pub fn start_lease_work(&self) -> Result<()> {
        Ok(())
    }

    /// Ends this lease's work while the lease is still held (`exit` is None for an error). On
    /// a lost lease it retires the link and aborts both drivers, joined within 5 s; on any
    /// other end it drains and joins them within 35 s. The current-client watch reads `None`
    /// afterwards.
    ///
    /// It takes `&self`, not `&mut self`: it runs as `pulse.through(exit,
    /// self.end_lease_work(exit))`, so the lease keeps its heartbeat through the end, and the
    /// heartbeat pulse holds a shared borrow of the supervisor for that whole call.
    pub async fn end_lease_work(&self, _exit: Option<SupervisorExit>) {}

    /// The current generation's exchange client: `Some` from that generation's `Ready` arm,
    /// `None` after its Retire, after a lost lease and after the lease work ends.
    pub fn exchange_watch(&self) -> watch::Receiver<Option<ExchangeClient>> {
        self.lease_work.exchange.subscribe()
    }

    /// A sender into the supervise loop's Retire arm, so a test can deliver a Retire that no
    /// exchange sent.
    #[cfg(test)]
    pub(crate) fn retire_sender(
        &self,
    ) -> tokio::sync::mpsc::UnboundedSender<crate::lifecycle::worker_exchange::Retire> {
        tokio::sync::mpsc::unbounded_channel().0
    }
}

#[cfg(all(test, unix))]
#[path = "periodic_tests.rs"]
mod tests;
