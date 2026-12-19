//! The stop and receipts lane: the pending delivery-receipt sweep a non-decision hook runs
//! before its handler (py routes/mcp/hooks.py:458-462), the stop runtime and the receipt inbox.
//! With no hub inbox drain bound it sweeps nothing; there is no stop runtime and no inbox, as the
//! door does today.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_sessions::processor::Processor;

use super::{LaneHandles, PendingReceiptSweep, SweepMode, TurnComposer, WorkerHandoff};
use crate::hook_handlers::composer::stop_ports::StopRuntime;
use crate::hook_inbox_drain::{AckWait, HubInboxDrain};
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;

#[cfg(test)]
mod tests;

/// Python's warning for a failed sweep. It names no session, path, receipt or error.
const SWEEP_FAILED: &str = "Pending delivery-receipt sweep failed";

pub(super) fn receipt_sweep(handles: &LaneHandles) -> Arc<dyn PendingReceiptSweep> {
    match &handles.drain {
        Some(drain) => Arc::new(DrainSweep(Arc::clone(drain))),
        None => Arc::new(UnboundReceiptSweep),
    }
}

/// The stop runtime over the lanes' own turn composer, worker handoff and processor.
pub(super) fn runtime(
    handles: &LaneHandles,
    turns: Arc<dyn TurnComposer>,
    worker_handoff: Arc<dyn WorkerHandoff>,
    processor: Option<Arc<Processor>>,
) -> Option<Arc<StopRuntime>> {
    let ops = WorkerOps::clone(&handles.worker_ops);
    runtime_with(handles, turns, worker_handoff, processor, ops)
}

/// The stop runtime whose provider resume reaches the worker through `ops`.
fn runtime_with<C: WorkerChannel + Send + Sync + 'static>(
    _handles: &LaneHandles,
    _turns: Arc<dyn TurnComposer>,
    _worker_handoff: Arc<dyn WorkerHandoff>,
    _processor: Option<Arc<Processor>>,
    _ops: WorkerOps<C>,
) -> Option<Arc<StopRuntime>> {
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
