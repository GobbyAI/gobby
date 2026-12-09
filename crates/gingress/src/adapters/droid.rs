use std::io::{self, Read, Seek};

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::event::{HookEvent, HookResponse};
use gobby_workflows::seams::{CheckoutReads, NodeCheckoutBackend};
use serde_json::{Map, Value};

use crate::envelope::AdapterDelivery;

use super::{degradation::ContextError, help_routing::HelpRouting};

/// Droid hook translation with caller-admitted transcript input.
pub struct DroidAdapter<'a> {
    _origin: EpochScope,
    _help: &'a dyn HelpRouting,
}

impl<'a> DroidAdapter<'a> {
    pub fn new(origin: EpochScope, help: &'a dyn HelpRouting) -> Self {
        Self {
            _origin: origin,
            _help: help,
        }
    }

    pub fn translate_event<B: NodeCheckoutBackend, R: Read + Seek>(
        &self,
        _delivery: &AdapterDelivery<'_>,
        _checkout: &mut CheckoutReads<'_, B>,
        _transcript: Option<&mut R>,
    ) -> io::Result<Option<HookEvent>> {
        Ok(None)
    }

    pub fn translate_response(
        &self,
        _hook_type: &str,
        _response: HookResponse,
    ) -> Result<Map<String, Value>, ContextError> {
        Ok(Map::new())
    }
}
