use std::convert::Infallible;

use gobby_workflows::event::{HookEvent, HookResponse};
use serde_json::{Map, Value};

use crate::adapters::{Adapter, AdapterKind};
use crate::envelope::AdapterDelivery;

pub struct GitAdapter;

impl Adapter for GitAdapter {
    type Event = HookEvent;
    type Response = HookResponse;
    type Error = Infallible;

    fn kind(&self) -> AdapterKind {
        AdapterKind::Git
    }

    fn translate_to_hook_event(
        &self,
        _delivery: &AdapterDelivery<'_>,
    ) -> Result<Option<Self::Event>, Self::Error> {
        Ok(None)
    }

    fn translate_from_hook_response(
        &self,
        _response: Self::Response,
    ) -> Result<Map<String, Value>, Self::Error> {
        Ok(Map::new())
    }
}
