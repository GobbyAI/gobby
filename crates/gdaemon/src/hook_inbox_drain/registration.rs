//! Registers the drain for `RecoverySlot::HookInboxDrain` with the recovery registry in the
//! family context.
//!
//! Fails closed: with no owner-table row that gives the slot to the hooks family, the recovery
//! driver would select the slot as Legacy and run any registered step under every backend, so
//! nothing is registered (R23319-C4ARM-1bc4bce4, condition P-a). The cut that contributes the
//! row (Flip A) is what makes registration take effect.

use super::{HubInboxDrain, ReplayDispatch};
use crate::hook_receipt_ack::ReceiptAck;
use gobby_core::family::FamilyContext;
use std::sync::Arc;

impl HubInboxDrain {
    /// Builds the drain and registers it as the hooks family's step for
    /// `RecoverySlot::HookInboxDrain`. Returns the registered drain, or None when nothing was
    /// registered.
    pub fn register(
        _ctx: &FamilyContext,
        _dispatch: Arc<dyn ReplayDispatch>,
        _receipts: Arc<dyn ReceiptAck>,
    ) -> Option<Arc<Self>> {
        None
    }
}
