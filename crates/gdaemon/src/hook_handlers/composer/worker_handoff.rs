//! Throwaway D75 handoff delivery hops into Python (S3-DELETE deletes this file).
//!
//! At flip A Python owns staged handoff delivery and its claim. A native hook that decides
//! a hop is needed asks Python through the one allow-listed `handoff_delivery` worker op.
//! Every hop is infallible: a failed or lost hop logs one fixed warning, and the hook
//! still answers.

use tokio::time::Instant;

use gobby_workflows::event::HookEvent;

use super::provider_recovery::WakeBinding;
use crate::lifecycle::{worker_handshake::WorkerChannel, worker_ops::WorkerOps};

/// The worker op every hop sends.
pub const HANDOFF_DELIVERY_OP: &str = "handoff_delivery";

/// The one warning a failed hop logs; it never carries the worker's error text.
pub const HOP_FAILED_WARNING: &str = "Python handoff delivery hop did not complete";

pub struct WorkerOpsHandoff<'a, C> {
    pub worker: &'a WorkerOps<C>,
    pub deadline: Instant,
}

impl<C: WorkerChannel + Send + 'static> WorkerOpsHandoff<'_, C> {
    /// T17: a successful `set_handoff` completion on AFTER_TOOL.
    pub async fn after_tool(&self, _binding: WakeBinding<'_>, _event: &HookEvent) {}

    /// A22: a STOP that may recover a staged delivery whose AFTER_TOOL never came.
    pub async fn stop(&self, _binding: WakeBinding<'_>) {}

    /// M8: a confirmed compact boundary.
    pub async fn compact_boundary(&self, _binding: WakeBinding<'_>) {}

    /// A27: watch a Codex compact that no handoff dispatch submitted.
    pub async fn codex_compact_watch(&self, _binding: WakeBinding<'_>) {}
}

#[cfg(test)]
mod tests;
