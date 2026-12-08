//! Invocation-bound Codex hook adapter scaffold.

use std::error::Error;

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::event::{HookEvent, HookResponse};
use gobby_workflows::seams::{CheckoutReads, NodeCheckoutBackend};
use serde_json::{Map, Value};

use super::{Adapter, AdapterKind};
use crate::envelope::AdapterDelivery;

pub type CodexAdapterError = Box<dyn Error + Send + Sync>;

pub struct CodexAdapter<'a, 'checkout, B: NodeCheckoutBackend> {
    _hook_type: &'a str,
    _scope: EpochScope,
    _checkout: &'a mut CheckoutReads<'checkout, B>,
}

impl<'a, 'checkout, B: NodeCheckoutBackend> CodexAdapter<'a, 'checkout, B> {
    pub fn new(
        hook_type: &'a str,
        scope: EpochScope,
        checkout: &'a mut CheckoutReads<'checkout, B>,
    ) -> Self {
        Self {
            _hook_type: hook_type,
            _scope: scope,
            _checkout: checkout,
        }
    }
}

impl<B: NodeCheckoutBackend> Adapter for CodexAdapter<'_, '_, B> {
    type Event = HookEvent;
    type Response = HookResponse;
    type Error = CodexAdapterError;

    fn kind(&self) -> AdapterKind {
        AdapterKind::CodexHooks
    }

    fn translate_to_hook_event(
        &self,
        _delivery: &AdapterDelivery<'_>,
    ) -> Result<Option<HookEvent>, Self::Error> {
        Ok(None)
    }

    fn translate_from_hook_response(
        &self,
        _response: HookResponse,
    ) -> Result<Map<String, Value>, Self::Error> {
        Ok(Map::new())
    }
}
