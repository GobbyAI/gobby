use gobby_pipelines::executor::{BoxFuture, PipelineEvents};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::websocket::broker::BroadcastBroker;

pub struct PipelineEventHost;

impl PipelineEventHost {
    pub fn new(_broker: BroadcastBroker) -> Self {
        Self
    }
}

impl PipelineEvents for PipelineEventHost {
    fn emit<'a>(
        &'a self,
        _event: &'a str,
        _execution_id: Uuid,
        _payload: Map<String, Value>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("pipeline event is unavailable".into()) })
    }
}
