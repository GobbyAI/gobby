//! Test-owned staging and delivery contracts. No external effect is invoked.

use gobby_workflows::engine::receipt_effects::StagedEffects;

#[derive(Debug, Clone, Copy)]
pub enum DenialInput<'a> {
    Complete(&'a str),
    Incomplete {
        readable_marker: Option<&'a str>,
        opaque_reference: Option<&'a str>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenialDelivery {
    Complete(String),
    Omitted {
        marker: String,
        opaque_reference: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryRefusal {
    ReasonUnavailable,
}

pub trait EffectSubject {
    fn merge_stage(&self, current: &StagedEffects, incoming: &StagedEffects) -> StagedEffects;
    fn deliver_denial(&self, input: DenialInput<'_>) -> Result<DenialDelivery, DeliveryRefusal>;
}

pub fn subject() -> impl EffectSubject {
    NoExternalEffects
}

struct NoExternalEffects;

impl EffectSubject for NoExternalEffects {
    fn merge_stage(&self, current: &StagedEffects, _incoming: &StagedEffects) -> StagedEffects {
        current.clone()
    }

    fn deliver_denial(&self, _input: DenialInput<'_>) -> Result<DenialDelivery, DeliveryRefusal> {
        Err(DeliveryRefusal::ReasonUnavailable)
    }
}
