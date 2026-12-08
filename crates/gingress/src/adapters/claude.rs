use std::{error::Error, io, path::Path};

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::event::{HookEvent, HookResponse};
use serde_json::{Map, Value};

use super::degradation::{ContextEffect, ContextPiece};
use super::{Adapter, AdapterKind};
use crate::envelope::AdapterDelivery;

pub type ClaudeAdapterError = Box<dyn Error + Send + Sync>;

type SpillReader<'a> = dyn Fn(&Path) -> io::Result<String> + 'a;

pub struct ClaudeAdapter<'a> {
    hook_type: &'a str,
    scope: EpochScope,
    spill_reader: &'a SpillReader<'a>,
}

impl<'a> ClaudeAdapter<'a> {
    pub fn new(hook_type: &'a str, scope: EpochScope) -> Self {
        Self {
            hook_type,
            scope,
            spill_reader: &|path| std::fs::read_to_string(path),
        }
    }

    pub fn with_spill_reader(mut self, reader: &'a SpillReader<'a>) -> Self {
        self.spill_reader = reader;
        self
    }

    pub fn render_with_context(
        &self,
        _response: HookResponse,
        _pending: Option<Vec<ContextPiece>>,
        _limit: usize,
        _effect: impl FnMut(ContextEffect) -> Result<(), String>,
    ) -> Result<Map<String, Value>, ClaudeAdapterError> {
        let _ = self.hook_type;
        Ok(Map::new())
    }
}

impl Adapter for ClaudeAdapter<'_> {
    type Event = HookEvent;
    type Response = HookResponse;
    type Error = ClaudeAdapterError;

    fn kind(&self) -> AdapterKind {
        AdapterKind::ClaudeCode
    }

    fn translate_to_hook_event(
        &self,
        _delivery: &AdapterDelivery<'_>,
    ) -> Result<Option<HookEvent>, Self::Error> {
        let _ = (self.scope, self.spill_reader);
        Ok(None)
    }

    fn translate_from_hook_response(
        &self,
        response: HookResponse,
    ) -> Result<Map<String, Value>, Self::Error> {
        self.render_with_context(
            response,
            None,
            super::context_delivery::ADDITIONAL_CONTEXT_LIMIT,
            |_| Ok(()),
        )
    }
}
