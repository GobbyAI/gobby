//! The stop and receipts lane: the pending delivery-receipt sweep. Unbound: nothing swept, as
//! the door does today.

use std::sync::Arc;

use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;

use super::{LaneHandles, PendingReceiptSweep};

pub(super) fn receipt_sweep(_handles: &LaneHandles) -> Arc<dyn PendingReceiptSweep> {
    Arc::new(UnboundReceiptSweep)
}

struct UnboundReceiptSweep;

impl PendingReceiptSweep for UnboundReceiptSweep {
    fn sweep<'a>(&'a self, _scope: &'a EpochScope) -> BoxFut<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}
