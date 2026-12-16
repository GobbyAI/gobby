//! Read-only capability status and embedding diagnostics.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::AiState;
use crate::config::AiConfigSnapshot;
use crate::registry::{CapabilityRegistry, embedding_binding};

const OPENAI_CLOUD_ENDPOINT: &str = "https://api.openai.com/v1";

/// Voice-owned audio facts supplied to the capability status projection.
#[derive(Default)]
pub struct VoiceAudioStatus {
    pub whisper: Option<WhisperAudioStatus>,
    pub openai_compatible: Vec<OpenAiAudioStatus>,
}

/// Whisper configuration and resolved availability, with no probe side effects.
pub struct WhisperAudioStatus {
    pub model: String,
    pub device: String,
    pub compute_type: String,
    pub availability: WhisperAvailability,
}

/// The Voice subsystem's decision about the local Whisper binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhisperAvailability {
    VoiceDisabled,
    SttDisabled,
    RuntimeUnavailable,
    Available,
}

/// Public status fields for a compatible audio endpoint in provider order.
pub struct OpenAiAudioStatus {
    pub provider: String,
    pub url: String,
    pub model: String,
    pub transcription_enabled: bool,
    pub translation_enabled: bool,
    pub timeout_seconds: f64,
}

/// Returns the read-only capability snapshot for a supplied Voice status.
pub fn llm_status(state: &AiState, _voice: &VoiceAudioStatus) -> Value {
    CapabilityRegistry::build(state).status_snapshot()
}

fn endpoint(config: &AiConfigSnapshot) -> String {
    config
        .embedding_display_endpoint()
        .unwrap_or_else(|| OPENAI_CLOUD_ENDPOINT.into())
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

pub(crate) async fn embedding_status(State(state): State<Arc<AiState>>) -> Response {
    let config = state.config();
    let config = config.as_deref();
    let binding = embedding_binding(config);
    let fields = config.and_then(AiConfigSnapshot::embedding_status_fields);
    let model = fields.map(|(model, _, _)| model);
    let dim = fields.map(|(_, _, dim)| dim);
    let api_base_configured = fields.is_some_and(|(_, configured, _)| configured);
    let api_key_configured = config.is_some_and(|c| c.has_secret_value("ai.embeddings.api_key"));
    let endpoint = config.map(endpoint);
    let mut metadata = serde_json::Map::new();
    if let Some(dim) = binding.metadata.get("dim") {
        metadata.insert("dim".into(), dim.clone());
    }
    metadata.insert("endpoint".into(), json!(endpoint));
    metadata.insert("api_base_configured".into(), json!(api_base_configured));
    metadata.insert("api_key_configured".into(), json!(api_key_configured));
    let capability = binding.capability.value();
    json_response(
        StatusCode::OK,
        json!({
            "embedding_enabled": binding.available,
            "capability": capability,
            "available": binding.available,
            "state": if binding.available { "available" } else { "unavailable" },
            "provider": binding.provider,
            "model": model,
            "dim": dim,
            "reason": binding.reason,
            "endpoint": endpoint,
            "api_base_configured": api_base_configured,
            "api_key_configured": api_key_configured,
            "metadata": metadata,
            "bindings": [{
                "capability": capability,
                "provider": binding.provider,
                "adapter_style": binding.adapter_style.value(),
                "available": binding.available,
                "reason": binding.reason,
                "models": binding.models,
                "strict_models": binding.strict_models,
                "metadata": binding.metadata,
            }],
        }),
    )
}

pub(crate) async fn embeddings_doctor(State(state): State<Arc<AiState>>) -> Response {
    let config = state.config();
    let Some((config, model, dim)) = config.as_deref().and_then(|config| {
        let (model, _, dim) = config.embedding_status_fields()?;
        Some((config, model, dim))
    }) else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "Daemon config not found"}),
        );
    };
    json_response(
        StatusCode::OK,
        json!({
            "endpoint": endpoint(config),
            "model": model,
            "dim": dim,
        }),
    )
}
