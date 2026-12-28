//! The stop and receipts lane: the pending delivery-receipt sweep a non-decision hook runs
//! before its handler (py routes/mcp/hooks.py:458-462), the stop runtime and the receipt inbox.
//! With no hub inbox drain bound it sweeps nothing. The receipt inbox is the hook inbox under the
//! Gobby home. The stop runtime needs the lanes' processor, and nothing in production reads it yet.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_sessions::processor::Processor;
use gobby_sessions::status_sink_from;

use self::resume::WorkerResume;
use self::terminal::LaneStopTerminal;
use super::{LaneHandles, PendingReceiptSweep, SweepMode, TurnComposer, WorkerHandoff};
use crate::hook_handlers::composer::stop_ports::StopRuntime;
use crate::hook_inbox_drain::{AckWait, HubInboxDrain};
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;

mod resume;
mod terminal;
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
    handles: &LaneHandles,
    turns: Arc<dyn TurnComposer>,
    worker_handoff: Arc<dyn WorkerHandoff>,
    processor: Option<Arc<Processor>>,
    ops: WorkerOps<C>,
) -> Option<Arc<StopRuntime>> {
    let processor = processor?;
    let status = status_sink_from(
        Arc::clone(&handles.publisher),
        Some(Arc::clone(&handles.status)),
        Some(Arc::clone(&handles.activity)),
    );
    let terminal = LaneStopTerminal::new(handles, turns, worker_handoff, status.clone());
    Some(Arc::new(StopRuntime {
        pool: Arc::clone(&handles.pool),
        status,
        processor,
        terminal: Arc::new(terminal),
        attached_speech: handles.attached_speech.clone(),
        resume_wake: Arc::new(WorkerResume::new(Arc::clone(&handles.pool), ops)),
    }))
}

/// The hook inbox ghook writes its ACKs to, `<gobby_home>/hooks/inbox`, from which a local
/// decision hook settles its session's prior delivery receipt.
pub(super) fn receipt_inbox(handles: &LaneHandles) -> Option<PathBuf> {
    Some(handles.home.join("hooks").join("inbox"))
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
