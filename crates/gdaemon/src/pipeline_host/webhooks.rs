use std::collections::BTreeMap;

use gobby_core::webhook_transport::{Resolver, WebhookError, WebhookResponse};
use gobby_pipelines::executions::PipelineExecution;
use serde_json::Value;

pub struct PreparedWebhook {
    pub url: String,
    pub method: String,
    pub headers: BTreeMap<String, String>,
    pub payload: Value,
}

impl PreparedWebhook {
    pub fn approval_pending(
        _base_url: &str,
        _execution: &PipelineExecution,
        _pipeline: &Value,
        _step_id: &str,
        _token: &str,
        _message: &str,
    ) -> Option<Self> {
        None
    }

    pub fn completed(_execution: &PipelineExecution, _pipeline: &Value) -> Option<Self> {
        None
    }

    pub fn failed(_execution: &PipelineExecution, _pipeline: &Value, _error: &str) -> Option<Self> {
        None
    }

    pub async fn deliver(&self, _resolver: &dyn Resolver) -> Result<(), &'static str> {
        Err("pipeline webhook is unavailable")
    }

    pub(super) fn delivery_result(
        _result: Result<WebhookResponse, WebhookError>,
    ) -> Result<(), &'static str> {
        Err("pipeline webhook is unavailable")
    }
}
