//! The stop and receipts lane: the pending delivery-receipt sweep a non-decision hook runs
//! before its handler (py routes/mcp/hooks.py:458-462), the stop runtime and the receipt inbox.
//! With no hub inbox drain bound it sweeps nothing; there is no stop runtime and no inbox, as the
//! door does today.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;

use super::{LaneHandles, PendingReceiptSweep, SweepMode};
use crate::hook_handlers::composer::stop_ports::StopRuntime;
use crate::hook_inbox_drain::{AckWait, HubInboxDrain};

/// Python's warning for a failed sweep. It names no session, path, receipt or error.
const SWEEP_FAILED: &str = "Pending delivery-receipt sweep failed";

pub(super) fn receipt_sweep(handles: &LaneHandles) -> Arc<dyn PendingReceiptSweep> {
    match &handles.drain {
        Some(drain) => Arc::new(DrainSweep(Arc::clone(drain))),
        None => Arc::new(UnboundReceiptSweep),
    }
}

pub(super) fn runtime(_handles: &LaneHandles) -> Option<Arc<StopRuntime>> {
    None
}

pub(super) fn receipt_inbox(_handles: &LaneHandles) -> Option<PathBuf> {
    None
}

struct UnboundReceiptSweep;

impl PendingReceiptSweep for UnboundReceiptSweep {
    fn sweep<'a>(
        &'a self,
        _scope: &'a EpochScope,
        _mode: SweepMode,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// Settles every pending acknowledgement through the gated hub drain; a failure only logs. A
/// replayed hook runs inside a drain pass, so it settles with one lock try and never waits on
/// its own pass.
struct DrainSweep(Arc<HubInboxDrain>);

impl PendingReceiptSweep for DrainSweep {
    fn sweep<'a>(
        &'a self,
        _scope: &'a EpochScope,
        mode: SweepMode,
    ) -> BoxFut<'a, anyhow::Result<()>> {
        let wait = match mode {
            SweepMode::Live => AckWait::Live,
            SweepMode::Replay => AckWait::Replay,
        };
        Box::pin(async move {
            if self.0.settle_acks(wait).await.is_err() {
                tracing::warn!(target: "gobby.hooks", "{SWEEP_FAILED}");
            }
            Ok(())
        })
    }
}
