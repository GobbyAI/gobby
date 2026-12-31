//! Registers the native hook door's shared inbox drain with recovery.

use super::{HubInboxDrain, ReplayDispatch, classification::BarrierClassifier};
use crate::hook_receipt_ack::ReceiptAck;
use crate::native_pools::ActiveLeasePool;
use gobby_core::family::FamilyContext;
use gobby_core::recovery_step::{RecoveryRefused, RecoveryRegistry, RecoverySlot, StepTiming};
use std::sync::Arc;

impl HubInboxDrain {
    pub(crate) fn register_classification(
        registry: &RecoveryRegistry,
        pool: Arc<ActiveLeasePool>,
    ) -> Result<(), RecoveryRefused> {
        registry.register(
            "hooks",
            RecoverySlot::HookBarrierClassification,
            StepTiming::EveryStart,
            Arc::new(BarrierClassifier(pool)),
        )
    }

    /// A family context alone has no composed native hook door to register.
    pub fn register(
        _ctx: &FamilyContext,
        _dispatch: Arc<dyn ReplayDispatch>,
        _receipts: Arc<dyn ReceiptAck>,
    ) -> Option<Arc<Self>> {
        None
    }

    pub(crate) fn register_shared(
        self: &Arc<Self>,
        registry: &RecoveryRegistry,
    ) -> Result<(), RecoveryRefused> {
        registry.register(
            "hooks",
            RecoverySlot::HookInboxDrain,
            StepTiming::EveryStart,
            self.clone(),
        )
    }
}
