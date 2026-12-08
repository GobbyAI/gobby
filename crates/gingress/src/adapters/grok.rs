//! Grok hook adapter boundary.

use std::{io, path::Path};

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::{
    event::{HookEvent, HookResponse},
    seams::{CheckoutReads, NodeCheckoutBackend},
};
use serde_json::{Map, Value};

use crate::envelope::AdapterDelivery;

/// A reader bound at ingress to one trusted local provider-session spill directory.
/// Delivery text never supplies the root or the path that is opened.
pub struct GrokSpillReader;

impl GrokSpillReader {
    /// Admit an independently trusted spill directory supplied by the caller.
    pub fn new(_trusted_root: &Path) -> io::Result<Self> {
        Ok(Self)
    }
}

/// Grok translation for an admitted delivery origin.
pub struct GrokAdapter;

impl GrokAdapter {
    pub fn new(_origin: EpochScope) -> Self {
        Self
    }

    pub fn translate_event<B: NodeCheckoutBackend>(
        &self,
        _delivery: &AdapterDelivery<'_>,
        _checkout: &mut CheckoutReads<'_, B>,
        _spill: Option<&GrokSpillReader>,
    ) -> io::Result<Option<HookEvent>> {
        Ok(None)
    }

    pub fn translate_response(
        &self,
        _hook_type: &str,
        _response: HookResponse,
    ) -> Map<String, Value> {
        Map::new()
    }
}
