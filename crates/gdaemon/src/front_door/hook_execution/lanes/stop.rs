//! The stop and receipts lane: the pending delivery-receipt sweep a non-decision hook runs
//! before its handler (py routes/mcp/hooks.py:458-462). With no hub inbox drain bound it sweeps
//! nothing, as the door does today.
//!
//! Dormant difference: the port carries no replay signal until A19, so every sweep settles with
//! `AckWait::Live`. Chain point 2 is wired only by S-b, which carries A19; the change that lands
//! A19 maps `SweepMode::Replay` to `AckWait::Replay` here.

use std::sync::Arc;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;

use super::{LaneHandles, PendingReceiptSweep};
use crate::hook_inbox_drain::{AckWait, HubInboxDrain};

/// Python's warning for a failed sweep. It names no session, path, receipt or error.
const SWEEP_FAILED: &str = "Pending delivery-receipt sweep failed";

pub(super) fn receipt_sweep(handles: &LaneHandles) -> Arc<dyn PendingReceiptSweep> {
    match &handles.drain {
        Some(drain) => Arc::new(DrainSweep(Arc::clone(drain))),
        None => Arc::new(UnboundReceiptSweep),
    }
}

struct UnboundReceiptSweep;

impl PendingReceiptSweep for UnboundReceiptSweep {
    fn sweep<'a>(&'a self, _scope: &'a EpochScope) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// Settles every pending acknowledgement through the gated hub drain; a failure only logs.
struct DrainSweep(Arc<HubInboxDrain>);

impl PendingReceiptSweep for DrainSweep {
    fn sweep<'a>(&'a self, _scope: &'a EpochScope) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async move {
            if self.0.settle_acks(AckWait::Live).await.is_err() {
                tracing::warn!(target: "gobby.hooks", "{SWEEP_FAILED}");
            }
            Ok(())
        })
    }
}
