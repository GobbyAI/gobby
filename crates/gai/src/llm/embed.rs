//! Embedding generation HTTP semantics and provider-response decoding.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::extract::rejection::BytesRejection;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use serde_json::{Value, json};

use crate::AiState;
use crate::registry::{CapabilityBinding, embedding_binding};

use super::embed_transport::{
    PreparedEmbedding, TransportFailure, post_embeddings, prepare_embeddings,
};
use super::readiness::{
    is_lm_studio_endpoint, is_ollama_endpoint, recover_lm_studio, reload_model,
};

pub(crate) const BODY_LIMIT: usize = 16 * 1024 * 1024;
/// Python's `_DEFAULT_MAX_RETRIES`, and the health check's `max_retries=1`.
const APP_MAX_RETRIES: u32 = 5;
const HEALTH_MAX_RETRIES: u32 = 1;

/// Whether a failed local connection may start LM Studio recovery. The readiness health probe
/// passes `Off`: it runs inside readiness, so its own recovery would re-enter readiness.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Recovery {
    Allowed,
    Off,
}

#[derive(Clone)]
pub(crate) enum EmbedError {
    Detail(String),
    Generic,
}

impl EmbedError {
    fn response(self) -> Response {
        match self {
            Self::Detail(detail) => {
                json_response(StatusCode::BAD_REQUEST, json!({"detail": detail}))
            }
            Self::Generic => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"detail": "Embedding generation failed"}),
            ),
        }
    }
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn unavailable(binding: CapabilityBinding) -> Response {
    let capability = binding.capability.value();
    json_response(
        StatusCode::BAD_REQUEST,
        json!({
            "error": "capability_unavailable",
            "capability": capability,
            "available": false,
            "reason": binding.reason,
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

struct Payload {
    texts: Vec<String>,
    model: Option<String>,
    is_query: bool,
}

fn validation_error(kind: &str, loc: Value, message: &str, input: &Value) -> Value {
    json!({"type": kind, "loc": loc, "msg": message, "input": input})
}

fn query_flag(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(value) => Some(*value),
        Value::Number(n) if n.as_f64() == Some(1.0) => Some(true),
        Value::Number(n) if n.as_f64() == Some(0.0) => Some(false),
        Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "1" | "true" | "t" | "on" | "yes" | "y" => Some(true),
            "0" | "false" | "f" | "off" | "no" | "n" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn parse_payload(body: &[u8]) -> Result<Payload, Vec<Value>> {
    if body.is_empty() {
        return Err(vec![validation_error(
            "missing",
            json!(["body"]),
            "Field required",
            &Value::Null,
        )]);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| {
        vec![json!({
            "type": "json_invalid", "loc": ["body"], "msg": "JSON decode error", "input": {},
        })]
    })?;
    let Some(fields) = value.as_object() else {
        return Err(vec![validation_error(
            "model_attributes_type",
            json!(["body"]),
            "Input should be a valid dictionary or object to extract fields from",
            &value,
        )]);
    };
    let mut errors = Vec::new();
    let mut texts = Vec::new();
    match fields.get("input") {
        None => errors.push(validation_error(
            "missing",
            json!(["body", "input"]),
            "Field required",
            &value,
        )),
        Some(Value::String(text)) => texts.push(text.clone()),
        Some(Value::Array(items)) => {
            let mut list_errors = Vec::new();
            for (index, item) in items.iter().enumerate() {
                if let Some(text) = item.as_str() {
                    texts.push(text.into());
                } else {
                    list_errors.push(validation_error(
                        "string_type",
                        json!(["body", "input", "list[str]", index]),
                        "Input should be a valid string",
                        item,
                    ));
                }
            }
            if !list_errors.is_empty() {
                errors.push(validation_error(
                    "string_type",
                    json!(["body", "input", "str"]),
                    "Input should be a valid string",
                    &value["input"],
                ));
                errors.extend(list_errors);
            }
        }
        Some(input) => {
            errors.push(validation_error(
                "string_type",
                json!(["body", "input", "str"]),
                "Input should be a valid string",
                input,
            ));
            errors.push(validation_error(
                "list_type",
                json!(["body", "input", "list[str]"]),
                "Input should be a valid list",
                input,
            ));
        }
    }
    let is_query = match fields.get("is_query") {
        None => false,
        Some(value) => match query_flag(value) {
            Some(flag) => flag,
            None => {
                let (kind, message) = if value.is_string() || value.is_number() {
                    (
                        "bool_parsing",
                        "Input should be a valid boolean, unable to interpret input",
                    )
                } else {
                    ("bool_type", "Input should be a valid boolean")
                };
                errors.push(validation_error(
                    kind,
                    json!(["body", "is_query"]),
                    message,
                    value,
                ));
                false
            }
        },
    };
    // These optional string fields have the same validation shape; the two
    // reserved hints never enter the provider selection or cache key.
    for field in ["model", "project_id", "provider"] {
        if let Some(value) = fields.get(field) {
            if !value.is_null() && !value.is_string() {
                errors.push(validation_error(
                    "string_type",
                    json!(["body", field]),
                    "Input should be a valid string",
                    value,
                ));
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let model = fields
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_owned);
    Ok(Payload {
        texts,
        model,
        is_query,
    })
}

fn prefixed(text: &str, query: bool, model: &str, query_prefix: Option<&str>) -> String {
    if query {
        if let Some(prefix) = query_prefix.filter(|prefix| !prefix.is_empty()) {
            return format!("{prefix}{text}");
        }
    }
    if model.to_ascii_lowercase().contains("nomic") {
        let prefix = if query {
            "search_query: "
        } else {
            "search_document: "
        };
        return format!("{prefix}{text}");
    }
    text.into()
}

fn transport_error(error: TransportFailure) -> EmbedError {
    match error {
        TransportFailure::Unconfigured(detail) => EmbedError::Detail(detail),
        TransportFailure::Unresolved => EmbedError::Generic,
        TransportFailure::Connection => {
            EmbedError::Detail("Embedding generation failed: Connection error.".into())
        }
        TransportFailure::Timeout => {
            EmbedError::Detail("Embedding generation failed: Request timed out.".into())
        }
    }
}

fn malformed(prepared: &PreparedEmbedding) -> EmbedError {
    EmbedError::Detail(format!(
        "Embedding API returned malformed result for model={}, api_base={}",
        prepared.model(),
        prepared.display_base()
    ))
}

fn vector(value: &Value) -> Option<Vec<f64>> {
    match value {
        Value::Array(items) => items
            .iter()
            .map(|item| item.as_f64().filter(|number| number.is_finite()))
            .collect(),
        Value::String(encoded) => {
            let bytes = STANDARD.decode(encoded).ok()?;
            if bytes.len() % 4 != 0 {
                return None;
            }
            bytes
                .chunks_exact(4)
                .map(|chunk| {
                    let number = f32::from_le_bytes(chunk.try_into().ok()?);
                    number.is_finite().then_some(f64::from(number))
                })
                .collect()
        }
        _ => None,
    }
}

fn numeric_index(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_bool().map(|value| if value { 1.0 } else { 0.0 }))
        .filter(|n| n.is_finite())
}

fn printed_indices(indices: &[&Value]) -> String {
    if indices.iter().any(|index| numeric_index(index).is_none()) {
        return "[omitted]".into();
    }
    let values: Vec<_> = indices
        .iter()
        .map(|value| match value {
            Value::Bool(true) => "True".into(),
            Value::Bool(false) => "False".into(),
            _ => value.to_string(),
        })
        .collect();
    format!("[{}]", values.join(", "))
}

fn decode(
    body: &[u8],
    count: usize,
    prepared: &PreparedEmbedding,
) -> Result<Vec<Vec<f64>>, EmbedError> {
    let model = prepared.model();
    let base = prepared.display_base();
    let value: Value = serde_json::from_slice(body).map_err(|_| malformed(prepared))?;
    let rows = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| malformed(prepared))?;
    let mut decoded = Vec::with_capacity(rows.len());
    for row in rows {
        let index = row.get("index").ok_or_else(|| malformed(prepared))?;
        let vector = row
            .get("embedding")
            .and_then(vector)
            .ok_or_else(|| malformed(prepared))?;
        decoded.push((index, vector));
    }
    if decoded.is_empty() {
        return Err(EmbedError::Detail(format!(
            "Embedding API returned empty result for model={model}, api_base={base}"
        )));
    }
    if decoded.len() != count {
        return Err(EmbedError::Detail(format!(
            "Embedding API returned an unexpected number of results: model={model}, api_base={base}, expected={count}, actual={}",
            decoded.len()
        )));
    }
    if decoded
        .iter()
        .all(|(index, _)| numeric_index(index).is_some())
    {
        decoded.sort_by(|(left, _), (right, _)| {
            numeric_index(left)
                .unwrap_or_default()
                .total_cmp(&numeric_index(right).unwrap_or_default())
        });
    }
    if decoded
        .iter()
        .enumerate()
        .any(|(expected, (index, _))| numeric_index(index) != Some(expected as f64))
    {
        let expected: Vec<_> = (0..count).collect();
        let actual = printed_indices(&decoded.iter().map(|(index, _)| *index).collect::<Vec<_>>());
        return Err(EmbedError::Detail(format!(
            "Embedding API returned invalid result indices: model={model}, api_base={base}, expected={expected:?}, actual={actual}"
        )));
    }
    let mut vectors = Vec::with_capacity(count);
    for (index, (_, vector)) in decoded.into_iter().enumerate() {
        if vector.is_empty() {
            return Err(EmbedError::Detail(format!(
                "Embedding API returned an empty vector: model={model}, api_base={base}, index={index}"
            )));
        }
        if vector.len() != prepared.dim() as usize {
            return Err(EmbedError::Detail(format!(
                "Embedding dimension mismatch: model={model}, api_base={base}, expected_dim={}, index={index}, actual_dim={}",
                prepared.dim(),
                vector.len()
            )));
        }
        vectors.push(vector);
    }
    Ok(vectors)
}

/// The provider's error text as the SDK exposes it (`_get_api_error_message`), lowercased:
/// the `message` of the error object, or the raw body when there is none. It only selects a
/// recovery and is never published.
fn provider_message(body: &[u8]) -> String {
    let value: Option<Value> = serde_json::from_slice(body).ok();
    let data = value
        .as_ref()
        .map(|value| value.get("error").unwrap_or(value));
    let message = data.and_then(|data| {
        data.get("message").and_then(Value::as_str).or_else(|| {
            data.get("error").and_then(|nested| {
                nested
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| nested.as_str())
            })
        })
    });
    message
        .map_or_else(|| String::from_utf8_lossy(body).into_owned(), str::to_owned)
        .to_lowercase()
}

/// Python's `_fetch_embeddings`: the application-level rate-limit retries, and one recovery
/// with a single retried request after a local provider fails.
async fn fetch(
    state: &AiState,
    prepared: &PreparedEmbedding,
    input: Vec<String>,
    max_retries: u32,
    recovery: Recovery,
) -> Result<Vec<Vec<f64>>, EmbedError> {
    let base = prepared.base();
    for attempt in 0..=max_retries {
        let response = match post_embeddings(state, prepared, &input).await {
            Ok(response) => response,
            Err(failure @ (TransportFailure::Connection | TransportFailure::Timeout)) => {
                if recovery == Recovery::Off || !is_lm_studio_endpoint(base) {
                    return Err(transport_error(failure));
                }
                if !recover_lm_studio(state, prepared).await {
                    return Err(transport_error(failure));
                }
                return retry_once(state, prepared, &input, "LM Studio recovery").await;
            }
            Err(failure) => return Err(transport_error(failure)),
        };
        if response.status.is_success() {
            return decode(&response.body, input.len(), prepared);
        }
        let code = response.status.as_u16();
        match response.status {
            StatusCode::UNAUTHORIZED => {
                return Err(EmbedError::Detail(format!(
                    "Authentication failed: Error code: {code}"
                )));
            }
            StatusCode::NOT_FOUND => {
                let pull = provider_message(&response.body).contains("try pulling it first");
                if !pull
                    || !is_ollama_endpoint(base)
                    || !reload_model(state, prepared.native_model(), base).await
                {
                    return Err(EmbedError::Detail(format!(
                        "Model not found: Error code: {code}"
                    )));
                }
                return retry_once(state, prepared, &input, "model reload").await;
            }
            StatusCode::BAD_REQUEST
                if provider_message(&response.body).contains("no models loaded") =>
            {
                if !reload_model(state, prepared.native_model(), base).await {
                    return Err(EmbedError::Detail(format!(
                        "Embedding generation failed: Error code: {code}"
                    )));
                }
                return retry_once(state, prepared, &input, "model reload").await;
            }
            StatusCode::TOO_MANY_REQUESTS if attempt < max_retries => {
                let delay = f64::from(1_u32 << attempt) * state.host().jitter(0.8, 1.2);
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
            }
            StatusCode::TOO_MANY_REQUESTS => {
                return Err(EmbedError::Detail(format!(
                    "Rate limit exceeded after {} attempts: Error code: {code}",
                    max_retries + 1
                )));
            }
            _ => {
                return Err(EmbedError::Detail(format!(
                    "Embedding generation failed: Error code: {code}"
                )));
            }
        }
    }
    Err(EmbedError::Generic)
}

/// Python's `_retry_embeddings_after_reload`: one SDK call after a recovery. A provider or
/// transport error names the recovery (S4 rows 3 and 5); a decoding error is unchanged.
async fn retry_once(
    state: &AiState,
    prepared: &PreparedEmbedding,
    input: &[String],
    recovery: &str,
) -> Result<Vec<Vec<f64>>, EmbedError> {
    let after = |why: &str| EmbedError::Detail(format!("Embedding failed after {recovery}: {why}"));
    match post_embeddings(state, prepared, input).await {
        Ok(response) if response.status.is_success() => {
            decode(&response.body, input.len(), prepared)
        }
        Ok(response) => Err(after(&format!("Error code: {}", response.status.as_u16()))),
        Err(TransportFailure::Connection) => Err(after("Connection error.")),
        Err(TransportFailure::Timeout) => Err(after("Request timed out.")),
        Err(failure) => Err(transport_error(failure)),
    }
}

/// Python's `EmbeddingService.health_check`: one cached embedding of `health` with a single
/// rate-limit retry. Any failure is unhealthy. The probe runs inside readiness, which may run
/// inside a request's fill of this same text, so it neither joins an in-flight fill nor starts
/// LM Studio recovery: either would wait on, or re-enter, the pass that called it.
pub(crate) async fn health_check(state: &AiState, prepared: &PreparedEmbedding) -> bool {
    let text = prefixed("health", false, prepared.model(), None);
    let cache = &state.embedding_cache;
    let (model, endpoint) = (prepared.model(), prepared.endpoint_id());
    let dim = prepared.dim() as usize;
    if let Some(vector) = cache.cached(&text, model, endpoint, dim) {
        return !vector.is_empty();
    }
    let input = vec![text.clone()];
    let fetched = fetch(state, prepared, input, HEALTH_MAX_RETRIES, Recovery::Off).await;
    let Some(vector) = fetched.ok().and_then(|vectors| vectors.into_iter().next()) else {
        return false;
    };
    if vector.is_empty() || vector.len() != dim {
        return false;
    }
    cache.store(&text, model, endpoint, vector);
    true
}

pub(crate) async fn generate_embeddings(
    State(state): State<Arc<AiState>>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match body {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let payload = match parse_payload(&body) {
        Ok(payload) => payload,
        Err(errors) => {
            return json_response(StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": errors}));
        }
    };
    let config = state.config();
    let Some(config) = config.as_deref() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "Daemon config not found"}),
        );
    };
    let binding = embedding_binding(Some(config));
    if !binding.available {
        return unavailable(binding);
    }
    let Some((configured_model, _, dim)) = config.embedding_status_fields() else {
        return EmbedError::Generic.response();
    };
    let model = payload.model.as_deref().unwrap_or(configured_model);
    if payload.texts.is_empty() {
        return json_response(
            StatusCode::OK,
            json!({"embeddings": [], "model": model, "dim": dim}),
        );
    }
    let prepared = match prepare_embeddings(&state, config, payload.model.as_deref()).await {
        Ok(prepared) => prepared,
        Err(error) => return transport_error(error).response(),
    };
    let texts: Vec<_> = payload
        .texts
        .iter()
        .map(|text| {
            prefixed(
                text,
                payload.is_query,
                prepared.model(),
                prepared.query_prefix(),
            )
        })
        .collect();
    let embeddings = state
        .embedding_cache
        .generate(
            &texts,
            prepared.model(),
            prepared.endpoint_id(),
            prepared.dim() as usize,
            |misses| {
                fetch(
                    &state,
                    &prepared,
                    misses,
                    APP_MAX_RETRIES,
                    Recovery::Allowed,
                )
            },
        )
        .await;
    match embeddings {
        Ok(embeddings) => json_response(
            StatusCode::OK,
            json!({"embeddings": embeddings, "model": model, "dim": dim}),
        ),
        Err(error) => error.response(),
    }
}
