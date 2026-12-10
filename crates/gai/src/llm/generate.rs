//! `POST /api/llm/generate`: Python `servers/routes/llm.py:56-116` (payload and timeout
//! overrides) and `:221-278` (the handler), with the FastAPI request-validation body.

use std::sync::Arc;

use axum::Router;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use bytes::Bytes;
use serde_json::{Map, Value, json};

use super::generation::{GenerationError, TextGenerationRequest, TextGenerationService};
use super::images::{self, MAX_IMAGE_BYTES, MAX_REQUEST_IMAGES};
use crate::AiState;
use crate::config::GenerationBudgets;

/// Python reads the whole body before validating images, so the route must admit a request
/// whose images reach the per-image checks: eight 5 MiB images in base64 are 53.4 MiB, and the
/// remainder up to 64 MiB carries the prompt and other fields.
const GENERATE_BODY_LIMIT: usize = 64 * 1024 * 1024;
const _: () = assert!(MAX_REQUEST_IMAGES * MAX_IMAGE_BYTES.div_ceil(3) * 4 < GENERATE_BODY_LIMIT);

/// `TextGeneratePayload.effective_profile` default (llm.py:52).
const DEFAULT_PROFILE: &str = "feature_low";
const CALLER: &str = "llm-generate-route";

/// The generation route. It builds one service, so the circuit breaker persists across the
/// requests this router serves.
pub fn generation_router(state: Arc<AiState>) -> Router {
    let service = Arc::new(TextGenerationService::new(state));
    Router::new()
        .route(
            "/api/llm/generate",
            post(generate_text).layer(DefaultBodyLimit::max(GENERATE_BODY_LIMIT)),
        )
        .with_state(service)
}

async fn generate_text(State(service): State<Arc<TextGenerationService>>, body: Bytes) -> Response {
    let payload = match decode(&body) {
        Ok(payload) => payload,
        Err(errors) => {
            return json_response(StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": errors}));
        }
    };
    let Some(config) = service.state().config() else {
        return detail(StatusCode::SERVICE_UNAVAILABLE, "Daemon config not found");
    };
    let (candidate, cli_candidate, total) =
        timeout_overrides(&payload, &config.generation_budgets());
    let effective_profile = payload.effective_profile();
    let request = TextGenerationRequest {
        prompt: payload.prompt,
        provider: payload.provider,
        profile: effective_profile,
        candidates: payload.candidates,
        system_prompt: payload.system_prompt,
        model: payload.model,
        max_tokens: payload.max_tokens,
        reasoning_effort: payload.reasoning_effort,
        caller: Some(CALLER.into()),
        cwd: payload.cwd,
        candidate_timeout_seconds: candidate,
        cli_candidate_timeout_seconds: cli_candidate,
        total_timeout_seconds: total,
        // `payload.images or None`.
        images: payload.images.filter(|images| !images.is_empty()),
    };
    // Image bounds are checked before any provider I/O (llm.py:240-242).
    if let Some(inputs) = request.images.as_deref()
        && let Err(error) = images::prepare_image_inputs(inputs).await
    {
        return error_response(error);
    }
    match service.generate_result(request).await {
        Ok(result) => {
            let mut body = Map::new();
            body.insert("text".into(), json!(result.text));
            body.insert("capability".into(), json!("text_generate"));
            body.insert("provider".into(), json!(result.provider));
            body.insert("model".into(), json!(result.model));
            if let Some(usage) = result.usage {
                body.insert("usage".into(), Value::Object(usage));
            }
            if let Some(effort) = result.applied_reasoning_effort {
                body.insert("applied_reasoning_effort".into(), json!(effort));
            }
            json_response(StatusCode::OK, Value::Object(body))
        }
        Err(error) => error_response(error),
    }
}

/// The route's exception mapping (llm.py:268-278, `_capability_error_detail` :384-391).
fn error_response(error: GenerationError) -> Response {
    match error {
        GenerationError::Unavailable(error) => {
            let reason = error
                .reason
                .clone()
                .filter(|reason| !reason.is_empty())
                .unwrap_or_else(|| error.message());
            json_response(
                StatusCode::BAD_REQUEST,
                json!({
                    "code": "capability_unavailable",
                    "capability": "text_generate",
                    "provider": error.provider,
                    "model": error.model,
                    "reason": reason,
                }),
            )
        }
        GenerationError::Rejected(message) | GenerationError::ReasoningRejected(message) => {
            json_response(StatusCode::BAD_REQUEST, json!({"detail": message}))
        }
        GenerationError::Failed(_) => {
            detail(StatusCode::INTERNAL_SERVER_ERROR, "Text generation failed")
        }
    }
}

fn detail(status: StatusCode, message: &str) -> Response {
    json_response(status, json!({"detail": message}))
}

fn json_response(status: StatusCode, body: Value) -> Response {
    let body = serde_json::to_vec(&body).unwrap_or_default();
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// `_generation_timeout_overrides` (llm.py:84-116): payload budgets are capped by the
/// configured total; configured candidate budgets apply only once a total is requested.
fn timeout_overrides(
    payload: &Payload,
    budgets: &GenerationBudgets,
) -> (Option<f64>, Option<f64>, Option<f64>) {
    let total = payload
        .total_timeout_seconds
        .map(|total| total.min(budgets.timeout_seconds));
    let cap = total.unwrap_or(budgets.timeout_seconds);
    let candidate = match payload.candidate_timeout_seconds {
        Some(candidate) => Some(candidate.min(cap)),
        None => total.map(|_| budgets.candidate_timeout_seconds.min(cap)),
    };
    let cli_candidate = match payload.cli_candidate_timeout_seconds {
        Some(cli) => Some(cli.min(cap)),
        None => total.map(|_| budgets.cli_candidate_timeout_seconds.min(cap)),
    };
    (candidate, cli_candidate, total)
}

/// `TextGeneratePayload` (llm.py:56-81).
struct Payload {
    prompt: String,
    provider: Option<String>,
    profile: Option<String>,
    candidates: Vec<Value>,
    system_prompt: Option<String>,
    model: Option<String>,
    max_tokens: Option<u64>,
    reasoning_effort: Option<String>,
    cwd: Option<String>,
    candidate_timeout_seconds: Option<f64>,
    cli_candidate_timeout_seconds: Option<f64>,
    total_timeout_seconds: Option<f64>,
    images: Option<Vec<String>>,
}

impl Payload {
    /// `effective_profile` (llm.py:76-81): generic generation defaults to the LOW profile.
    fn effective_profile(&self) -> Option<String> {
        let explicit = [&self.provider, &self.model, &self.profile]
            .iter()
            .any(|value| value.as_deref().is_some_and(|value| !value.is_empty()))
            || !self.candidates.is_empty();
        if explicit {
            return self.profile.clone();
        }
        Some(DEFAULT_PROFILE.into())
    }
}

/// Decodes the body as FastAPI and pydantic validate it, collecting every field error in
/// declaration order into the 422 `detail` list.
fn decode(body: &[u8]) -> Result<Payload, Vec<Value>> {
    if body.is_empty() {
        return Err(vec![field_error(
            "missing",
            &[],
            "Field required",
            &Value::Null,
            None,
        )]);
    }
    let value: Value = serde_json::from_slice(body).map_err(|error| {
        vec![json!({
            "type": "json_invalid",
            "loc": ["body", json_error_position(body, &error)],
            "msg": "JSON decode error",
            "input": {},
            "ctx": {"error": json_error_reason(&error)},
        })]
    })?;
    let Value::Object(fields) = &value else {
        return Err(vec![field_error(
            "model_attributes_type",
            &[],
            "Input should be a valid dictionary or object to extract fields from",
            &value,
            None,
        )]);
    };
    let mut decoder = Decoder {
        body: &value,
        fields,
        errors: Vec::new(),
    };
    let prompt = decoder.prompt();
    let provider = decoder.optional_text("provider");
    let profile = decoder.optional_text("profile");
    let candidates = decoder.candidates();
    let system_prompt = if fields.contains_key("system_prompt") {
        decoder.optional_text("system_prompt")
    } else {
        decoder.optional_text("system")
    };
    let model = decoder.optional_text("model");
    let max_tokens = decoder.positive_integer("max_tokens");
    let reasoning_effort = decoder.optional_text("reasoning_effort");
    let cwd = decoder.optional_text("cwd");
    let candidate_timeout_seconds = decoder.positive_number("candidate_timeout_seconds");
    let cli_candidate_timeout_seconds = decoder.positive_number("cli_candidate_timeout_seconds");
    let total_timeout_seconds = decoder.positive_number("total_timeout_seconds");
    let images = decoder.images();
    if !decoder.errors.is_empty() {
        return Err(decoder.errors);
    }
    Ok(Payload {
        prompt,
        provider,
        profile,
        candidates,
        system_prompt,
        model,
        max_tokens,
        reasoning_effort,
        cwd,
        candidate_timeout_seconds,
        cli_candidate_timeout_seconds,
        total_timeout_seconds,
        images,
    })
}

/// The character offset Python's JSON decoder would report, from serde's line and column.
fn json_error_position(body: &[u8], error: &serde_json::Error) -> usize {
    let text = String::from_utf8_lossy(body);
    let line_start: usize = text
        .split_inclusive('\n')
        .take(error.line().saturating_sub(1))
        .map(|line| line.chars().count())
        .sum();
    line_start + error.column().saturating_sub(1)
}

/// serde's message without its trailing position.
fn json_error_reason(error: &serde_json::Error) -> String {
    let message = error.to_string();
    match message.rsplit_once(" at line ") {
        Some((reason, _)) => reason.to_owned(),
        None => message,
    }
}

fn field_error(
    kind: &str,
    location: &[Value],
    message: &str,
    input: &Value,
    context: Option<Value>,
) -> Value {
    let mut loc = vec![json!("body")];
    loc.extend_from_slice(location);
    let mut error = json!({"type": kind, "loc": loc, "msg": message, "input": input});
    if let Some(context) = context {
        error["ctx"] = context;
    }
    error
}

struct Decoder<'a> {
    body: &'a Value,
    fields: &'a Map<String, Value>,
    errors: Vec<Value>,
}

impl Decoder<'_> {
    fn error(&mut self, kind: &str, location: &[Value], message: &str, input: &Value) {
        self.errors
            .push(field_error(kind, location, message, input, None));
    }

    /// `prompt: str = Field(min_length=1)`.
    fn prompt(&mut self) -> String {
        match Map::get(self.fields, "prompt") {
            None => {
                let body = self.body;
                self.error("missing", &[json!("prompt")], "Field required", body);
                String::new()
            }
            Some(Value::String(prompt)) if prompt.is_empty() => {
                self.errors.push(field_error(
                    "string_too_short",
                    &[json!("prompt")],
                    "String should have at least 1 character",
                    &json!(prompt),
                    Some(json!({"min_length": 1})),
                ));
                String::new()
            }
            Some(Value::String(prompt)) => prompt.clone(),
            Some(other) => {
                self.error(
                    "string_type",
                    &[json!("prompt")],
                    "Input should be a valid string",
                    other,
                );
                String::new()
            }
        }
    }

    /// `str | None = None`.
    fn optional_text(&mut self, name: &str) -> Option<String> {
        match Map::get(self.fields, name) {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(other) => {
                self.error(
                    "string_type",
                    &[json!(name)],
                    "Input should be a valid string",
                    other,
                );
                None
            }
        }
    }

    /// `int | None = Field(default=None, gt=0)` in lax mode.
    fn positive_integer(&mut self, name: &str) -> Option<u64> {
        let input = match Map::get(self.fields, name) {
            None | Some(Value::Null) => return None,
            Some(input) => input,
        };
        let location = [json!(name)];
        let parsed: Result<i128, (&str, &str)> = match input {
            Value::Bool(flag) => Ok(i128::from(*flag)),
            Value::Number(number) => match (number.as_i64(), number.as_u64(), number.as_f64()) {
                (Some(value), _, _) => Ok(i128::from(value)),
                (_, Some(value), _) => Ok(i128::from(value)),
                (_, _, Some(value)) if value.fract() == 0.0 && value.abs() < 1e38 => {
                    Ok(value as i128)
                }
                _ => Err((
                    "int_from_float",
                    "Input should be a valid integer, got a number with a fractional part",
                )),
            },
            Value::String(text) => text.trim().parse::<i128>().map_err(|_| {
                (
                    "int_parsing",
                    "Input should be a valid integer, unable to parse string as an integer",
                )
            }),
            _ => Err(("int_type", "Input should be a valid integer")),
        };
        match parsed {
            Ok(value) if value > 0 => Some(u64::try_from(value).unwrap_or(u64::MAX)),
            Ok(_) => {
                self.errors.push(field_error(
                    "greater_than",
                    &location,
                    "Input should be greater than 0",
                    input,
                    Some(json!({"gt": 0})),
                ));
                None
            }
            Err((kind, message)) => {
                self.error(kind, &location, message, input);
                None
            }
        }
    }

    /// `float | None = Field(default=None, gt=0.0)` in lax mode.
    fn positive_number(&mut self, name: &str) -> Option<f64> {
        let input = match Map::get(self.fields, name) {
            None | Some(Value::Null) => return None,
            Some(input) => input,
        };
        let location = [json!(name)];
        let parsed = match input {
            Value::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
            Value::Number(number) => number.as_f64(),
            Value::String(text) => match text.trim().parse::<f64>() {
                Ok(value) => Some(value),
                Err(_) => {
                    self.error(
                        "float_parsing",
                        &location,
                        "Input should be a valid number, unable to parse string as a number",
                        input,
                    );
                    return None;
                }
            },
            _ => None,
        };
        let Some(value) = parsed else {
            self.error(
                "float_type",
                &location,
                "Input should be a valid number",
                input,
            );
            return None;
        };
        if value > 0.0 {
            return Some(value);
        }
        self.errors.push(field_error(
            "greater_than",
            &location,
            "Input should be greater than 0",
            input,
            Some(json!({"gt": 0.0})),
        ));
        None
    }

    /// `candidates: tuple[str | FeatureCandidateConfig | Mapping[str, object], ...] = ()`.
    /// Item shape is checked later by the service, as Python does.
    fn candidates(&mut self) -> Vec<Value> {
        let items = match Map::get(self.fields, "candidates") {
            None => return Vec::new(),
            Some(Value::Array(items)) => items,
            Some(other) => {
                self.error(
                    "tuple_type",
                    &[json!("candidates")],
                    "Input should be a valid tuple",
                    other,
                );
                return Vec::new();
            }
        };
        for (index, item) in items.iter().enumerate() {
            if item.is_string() || item.is_object() {
                continue;
            }
            for (member, kind, message) in [
                ("str", "string_type", "Input should be a valid string"),
                (
                    "FeatureCandidateConfig",
                    "model_type",
                    "Input should be a valid dictionary or instance of FeatureCandidateConfig",
                ),
                (
                    "Mapping[str, object]",
                    "dict_type",
                    "Input should be a valid dictionary",
                ),
            ] {
                let location = [json!("candidates"), json!(index), json!(member)];
                self.error(kind, &location, message, item);
            }
        }
        items.clone()
    }

    /// `images: list[str] | None = None`.
    fn images(&mut self) -> Option<Vec<String>> {
        let items = match Map::get(self.fields, "images") {
            None | Some(Value::Null) => return None,
            Some(Value::Array(items)) => items,
            Some(other) => {
                self.error(
                    "list_type",
                    &[json!("images")],
                    "Input should be a valid list",
                    other,
                );
                return None;
            }
        };
        let mut images = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            match item {
                Value::String(image) => images.push(image.clone()),
                other => self.error(
                    "string_type",
                    &[json!("images"), json!(index)],
                    "Input should be a valid string",
                    other,
                ),
            }
        }
        Some(images)
    }
}
