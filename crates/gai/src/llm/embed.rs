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

pub(crate) const BODY_LIMIT: usize = 16 * 1024 * 1024;
const APP_MAX_RETRIES: u32 = 5;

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

async fn fetch(
    state: &AiState,
    prepared: &PreparedEmbedding,
    input: Vec<String>,
) -> Result<Vec<Vec<f64>>, EmbedError> {
    for attempt in 0..=APP_MAX_RETRIES {
        let response = post_embeddings(state, prepared, &input)
            .await
            .map_err(transport_error)?;
        if response.status.is_success() {
            return decode(&response.body, input.len(), prepared);
        }
        let code = response.status.as_u16();
        match response.status {
            StatusCode::TOO_MANY_REQUESTS if attempt < APP_MAX_RETRIES => {
                let delay = f64::from(1_u32 << attempt) * state.host().jitter(0.8, 1.2);
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
            }
            StatusCode::TOO_MANY_REQUESTS => {
                return Err(EmbedError::Detail(format!(
                    "Rate limit exceeded after 6 attempts: Error code: {code}"
                )));
            }
            StatusCode::UNAUTHORIZED => {
                return Err(EmbedError::Detail(format!(
                    "Authentication failed: Error code: {code}"
                )));
            }
            StatusCode::NOT_FOUND => {
                return Err(EmbedError::Detail(format!(
                    "Model not found: Error code: {code}"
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
            |misses| fetch(&state, &prepared, misses),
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
