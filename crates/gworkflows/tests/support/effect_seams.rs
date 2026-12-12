//! Test-owned staging and delivery contracts. No external effect is invoked.

use gobby_workflows::engine::denial::deliver_denial;
pub use gobby_workflows::engine::denial::{DeliveryRefusal, DenialDelivery, DenialInput};
use gobby_workflows::engine::receipt_effects::StagedEffects;

pub trait EffectSubject {
    fn merge_stage(&self, current: &StagedEffects, incoming: &StagedEffects) -> StagedEffects;
    fn deliver_denial(&self, input: DenialInput<'_>) -> Result<DenialDelivery, DeliveryRefusal>;
}

pub fn subject() -> impl EffectSubject {
    ReceiptEffects
}

/// The engine's receipt merge and denial delivery.
struct ReceiptEffects;

impl EffectSubject for ReceiptEffects {
    fn merge_stage(&self, current: &StagedEffects, incoming: &StagedEffects) -> StagedEffects {
        current.merge(incoming)
    }

    fn deliver_denial(&self, input: DenialInput<'_>) -> Result<DenialDelivery, DeliveryRefusal> {
        deliver_denial(input)
    }
}
