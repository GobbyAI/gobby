use gobby_pipelines::executor::{BoxFuture, PipelineEvents};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::websocket::broker::{Batch, BroadcastBroker};

/// Publishes Python-compatible frames through the supplied broker.
///
/// Composition must bind the project and authorized human audience before activation.
pub struct PipelineEventHost {
    broker: BroadcastBroker,
}

impl PipelineEventHost {
    pub fn new(broker: BroadcastBroker) -> Self {
        Self { broker }
    }
}

impl PipelineEvents for PipelineEventHost {
    fn emit<'a>(
        &'a self,
        event: &'a str,
        execution_id: Uuid,
        mut payload: Map<String, Value>,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            payload.insert("type".into(), json!("pipeline_event"));
            payload.insert("event".into(), json!(event));
            payload.insert("execution_id".into(), json!(execution_id));
            payload.insert("timestamp".into(), json!(chrono::Utc::now().to_rfc3339()));
            let frame = Value::Object(payload);
            let batch = Batch::text(frame.to_string().into())
                .map_err(|_| "pipeline event exceeds broker limit".to_owned())?;
            self.broker.publish(&frame, &batch);
            Ok(())
        })
    }
}
