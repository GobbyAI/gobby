//! The stop and receipts lane: the pending delivery-receipt sweep, the stop runtime and the
//! receipt inbox. Unbound: nothing swept, no stop runtime and no inbox, as the door does today.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;

use super::{LaneHandles, PendingReceiptSweep, SweepMode};
use crate::hook_handlers::composer::stop_ports::StopRuntime;

pub(super) fn receipt_sweep(_handles: &LaneHandles) -> Arc<dyn PendingReceiptSweep> {
    Arc::new(UnboundReceiptSweep)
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
