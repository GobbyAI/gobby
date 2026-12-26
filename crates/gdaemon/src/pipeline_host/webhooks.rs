use std::collections::BTreeMap;
use std::time::Duration;

use gobby_core::webhook_transport::{
    Resolver, WebhookError, WebhookRequest, WebhookResponse, WebhookTransport,
};
use gobby_pipelines::executions::PipelineExecution;
use serde_json::{Value, json};

/// A pipeline notification ready for delivery through the restricted shared transport.
pub struct PreparedWebhook {
    pub(super) url: String,
    pub(super) method: String,
    pub(super) headers: BTreeMap<String, String>,
    pub(super) payload: Value,
}

impl PreparedWebhook {
    pub fn approval_pending(
        base_url: &str,
        execution: &PipelineExecution,
        pipeline: &Value,
        step_id: &str,
        token: &str,
        message: &str,
    ) -> Option<Self> {
        let base_url = base_url.trim_end_matches('/');
        Self::prepare(
            pipeline,
            "on_approval_pending",
            json!({
                "execution_id": execution.id,
                "pipeline_name": execution.pipeline_name,
                "step_id": step_id,
                "token": token,
                "message": message,
                "approve_url": format!("{base_url}/api/pipelines/approve/{token}"),
                "reject_url": format!("{base_url}/api/pipelines/reject/{token}"),
                "status": execution.status.as_str(),
            }),
        )
    }

    pub fn completed(execution: &PipelineExecution, pipeline: &Value) -> Option<Self> {
        let completed_at = execution
            .completed_at
            .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true));
        Self::prepare(
            pipeline,
            "on_complete",
            json!({
                "execution_id": execution.id,
                "pipeline_name": execution.pipeline_name,
                "status": execution.status.as_str(),
                "outputs": execution.outputs_json,
                "completed_at": completed_at,
            }),
        )
    }

    pub fn failed(execution: &PipelineExecution, pipeline: &Value, error: &str) -> Option<Self> {
        Self::prepare(
            pipeline,
            "on_failure",
            json!({
                "execution_id": execution.id,
                "pipeline_name": execution.pipeline_name,
                "status": execution.status.as_str(),
                "error": error,
            }),
        )
    }

    fn prepare(pipeline: &Value, kind: &str, payload: Value) -> Option<Self> {
        let endpoint = pipeline.get("webhooks")?.get(kind)?;
        let url = endpoint.get("url")?.as_str()?.to_owned();
        let method = endpoint
            .get("method")
            .map_or(Some("POST"), Value::as_str)?
            .to_owned();
        let mut headers = BTreeMap::new();
        if let Some(configured) = endpoint.get("headers") {
            for (name, value) in configured.as_object()? {
                headers.insert(name.to_ascii_lowercase(), value.as_str()?.to_owned());
            }
        }
        headers
            .entry("content-type".into())
            .or_insert_with(|| "application/json".into());
        Some(Self {
            url,
            method,
            headers,
            payload,
        })
    }

    pub async fn deliver(&self, resolver: &dyn Resolver) -> Result<(), &'static str> {
        let headers: Vec<_> = self
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let body = self.payload.to_string();
        let timeout = Duration::from_secs(30);
        let result = WebhookTransport { resolver }
            .execute(WebhookRequest {
                url: &self.url,
                method: &self.method,
                headers: &headers,
                body: Some(body.as_bytes()),
                allow_private_addresses: false,
                max_response_bytes: 1024 * 1024,
                max_attempts: 1,
                attempt_timeout: timeout,
                total_timeout: timeout,
                retry_delay: Duration::ZERO,
            })
            .await;
        Self::delivery_result(result)
    }

    pub(super) fn delivery_result(
        result: Result<WebhookResponse, WebhookError>,
    ) -> Result<(), &'static str> {
        let failure = match result {
            Ok(response) if (200..300).contains(&response.status) => return Ok(()),
            Ok(_) => "pipeline webhook HTTP failure",
            Err(WebhookError::AddressRefused) => "pipeline webhook target refused",
            Err(WebhookError::Timeout) => "pipeline webhook timed out",
            Err(
                WebhookError::InvalidRequest
                | WebhookError::HeaderRefused
                | WebhookError::MethodRefused,
            ) => "pipeline webhook request refused",
            Err(WebhookError::ResponseTooLarge) => "pipeline webhook response too large",
            Err(WebhookError::DeliveryFailed | WebhookError::Unavailable) => {
                "pipeline webhook transport failure"
            }
        };
        tracing::warn!("{failure}");
        Err(failure)
    }
}
