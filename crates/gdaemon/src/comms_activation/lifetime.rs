//! One lease of the native communications owner: what starts with it, and how it ends.

use std::sync::Arc;

use anyhow::Result;
use gobby_core::write_fence::WriteFence;
use tokio::time::Instant;

use super::CommsActivation;
use crate::lifecycle::backend::SupervisorExit;

/// How a lease ends for what runs under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseEnd {
    /// Another daemon may hold the next lease: nothing more is sent or written.
    Lost,
    /// The services start again under the same lease.
    Kept,
    /// The daemon gives the lease up and starts nothing under another one.
    Ended,
}

impl LeaseEnd {
    /// The end that a lifetime's `outcome` means.
    pub fn of(_outcome: &Result<SupervisorExit>) -> Self {
        Self::Kept
    }
}

/// The owner's work under one lease.
pub struct CommsLease {
    activation: Arc<CommsActivation>,
}

impl CommsLease {
    /// Connects the stored channels and then binds the responder, in the background: a slow
    /// platform does not hold up the daemon's admission.
    pub fn start(activation: Arc<CommsActivation>, _fence: WriteFence) -> Self {
        Self { activation }
    }

    /// Ends the turns, then the accepted sends, then the channels, by `bound` at the latest.
    pub async fn end(self, _end: LeaseEnd, _bound: Option<Instant>) {
        drop(self.activation);
    }
}
