//! `PUT /api/config/generation-endpoints/{endpoint_name}/activate`: probe a generation
//! endpoint, then store it with what the probe found. A port of Python's
//! `activate_generation_endpoint`, in its order.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Request as HttpRequest, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Response, StatusCode};
use axum::response::IntoResponse;
use gobby_core::admission::{json_media_type, json_text};
use gobby_core::config::{encode_dynamic_segment, is_secret_reference_key, public_policy};
use gobby_core::grant::deployment_token;
use gobby_core::route_family::ProxiedCheck;
use serde_json::{Map, Value, json};

use crate::RuntimeState;
use crate::active_credentials::open_binding;
use crate::config::{active_state, json_response};
use crate::config_patch::{committed_body, compare_receipt, write_failure};
use crate::config_write::{self, ConfigWrite, ConfigWriteError, MAX_REVISION};
use crate::json::{Json, py_eq};
use crate::preview::native_pointer;
use crate::probe::{self, ProbeEndpoint, ProbeError, ProbeOutcome};
use crate::secrets::SecretStore;
use crate::validation::candidate::{
    Binding, ConfigPatch, SecretUpdate, StoredConfig, desired_config,
};
use crate::validation::{ModelError, validate_model_messages};
use crate::verify::first_difference;

pub(crate) const PATH: &str = "/api/config/generation-endpoints/{endpoint_name}/activate";
const PATH_START: &str = "/api/config/generation-endpoints/";
const PATH_END: &str = "/activate";
const PREFIX: &str = "ai.generation.endpoints";
const ENDPOINT_MODEL: &str = "gobby.config.ai.GenerationEndpointConfig";
const GENERATION_MODEL: &str = "gobby.config.ai.GenerationConfig";
/// The declared answer to every body FastAPI's request model refuses (D17): its own
/// answer lists the input, key included.
const INVALID_REQUEST: &str = "invalid generation endpoint activation request";
/// FastAPI's answer to a JSON body that does not decode.
const UNDECODABLE_BODY: &str = "There was an error parsing the body";
const PROTOCOLS: [&str; 4] = ["openai-compatible", "lmstudio", "ollama", "vllm"];
const WIRE_APIS: [&str; 2] = ["chat-completions", "responses"];
const MEMBERS: [&str; 7] = [
    "expected_revision",
    "protocol",
    "wire_api",
    "api_base",
    "model",
    "api_key",
    "tool_chat",
];

/// The endpoint name Starlette matches `{endpoint_name}` against: the raw segment decoded
/// as `urllib.parse.unquote` decodes it.
pub(crate) fn endpoint_name(path: &str) -> Option<String> {
    let segment = path.strip_prefix(PATH_START)?.strip_suffix(PATH_END)?;
    Some(unquote(segment))
}

/// The row's gate: a decoded name holding `/` matches no Python route, so Python answers it.
pub(crate) fn names_one_segment(parts: &Parts) -> bool {
    endpoint_name(parts.uri.path()).is_some_and(|name| !name.contains('/'))
}

/// Escapes become bytes; the bytes decode as UTF-8 with each invalid sequence replaced.
fn unquote(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let digit = |index: usize| {
        bytes
            .get(index)
            .and_then(|byte| char::from(*byte).to_digit(16))
    };
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let (Some(high), Some(low)) = (digit(index + 1), digit(index + 2))
        {
            decoded.extend(u8::try_from(high * 16 + low));
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// `ActivateGenerationEndpointRequest`. It holds the request's key, so it has no `Debug`.
struct Activation {
    expected_revision: i64,
    protocol: String,
    wire_api: String,
    api_base: String,
    model: String,
    api_key: Option<String>,
    tool_chat: bool,
}

enum ParseFailure {
    /// FastAPI's 400: the body is JSON but does not decode.
    Undecodable,
    /// The request model refuses the body.
    Invalid,
}

/// FastAPI's body handling, then the request model in Python mode.
fn parse(content_type: Option<&HeaderValue>, body: &[u8]) -> Result<Activation, ParseFailure> {
    // FastAPI reads a body of another media type as bytes, which the model refuses.
    if content_type.is_some_and(|value| !json_media_type(value.as_bytes())) {
        return Err(ParseFailure::Invalid);
    }
    let text = json_text(body).ok_or(ParseFailure::Undecodable)?;
    let Ok(Json::Object(entries)) = Json::parse(&text) else {
        return Err(ParseFailure::Invalid);
    };
    // `json.loads` keeps the last of repeated members.
    let members: BTreeMap<&str, &Json> = entries
        .iter()
        .map(|(name, value)| (name.as_str(), value))
        .collect();
    if members.keys().any(|name| !MEMBERS.contains(name)) {
        return Err(ParseFailure::Invalid);
    }
    let text = |name: &str| match members.get(name) {
        Some(Json::Str(text)) => Some(text.clone()),
        _ => None,
    };
    let choice = |name: &str, allowed: &[&str], default: &str| match members.get(name) {
        None => Some(default.to_owned()),
        Some(Json::Str(text)) if allowed.contains(&text.as_str()) => Some(text.clone()),
        Some(_) => None,
    };
    let activation = (|| {
        Some(Activation {
            expected_revision: match members.get("expected_revision") {
                Some(Json::Int(digits)) => digits
                    .parse::<i64>()
                    .ok()
                    .filter(|revision| (0..=MAX_REVISION).contains(revision))?,
                _ => return None,
            },
            protocol: choice("protocol", &PROTOCOLS, "openai-compatible")?,
            wire_api: choice("wire_api", &WIRE_APIS, "responses")?,
            api_base: text("api_base")?,
            model: text("model")?,
            api_key: match members.get("api_key") {
                None | Some(Json::Null) => None,
                Some(Json::Str(key)) => Some(key.clone()),
                Some(_) => return None,
            },
            tool_chat: match members.get("tool_chat") {
                None => true,
                Some(value) => boolean(value)?,
            },
        })
    })();
    activation.ok_or(ParseFailure::Invalid)
}

/// pydantic's lax `bool`.
fn boolean(value: &Json) -> Option<bool> {
    match value {
        Json::Bool(value) => Some(*value),
        Json::Int(digits) => match digits.parse::<i8>() {
            Ok(0) => Some(false),
            Ok(1) => Some(true),
            _ => None,
        },
        Json::Float(number) if *number == 0.0 => Some(false),
        Json::Float(number) if *number == 1.0 => Some(true),
        Json::Str(text) => match text.to_ascii_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            _ => None,
        },
        _ => None,
    }
}

/// What stops the route with Python's unhandled-exception answer. It names a stage only,
/// never a value.
struct Fault(&'static str);

fn internal(fault: Fault) -> Response<Body> {
    tracing::error!(
        target: "gobby.runtime",
        "generation endpoint activation failed: {}",
        fault.0
    );
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"status": "error", "message": "Internal server error", "error_logged": true}),
    )
}

pub(crate) async fn activate(
    State(state): State<Arc<RuntimeState>>,
    request: HttpRequest,
) -> Response<Body> {
    let Some(name) = endpoint_name(request.uri().path()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let content_type = request.headers().get(CONTENT_TYPE).cloned();
    let body = match Bytes::from_request(request, &state).await {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let activation = match parse(content_type.as_ref(), &body) {
        Ok(activation) => activation,
        Err(failure) => return refused_body(failure),
    };
    run(&state, &name, &activation)
        .await
        .unwrap_or_else(internal)
}

fn refused_body(failure: ParseFailure) -> Response<Body> {
    match failure {
        ParseFailure::Undecodable => {
            json_response(StatusCode::BAD_REQUEST, json!({"detail": UNDECODABLE_BODY}))
        }
        ParseFailure::Invalid => json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": INVALID_REQUEST}),
        ),
    }
}

fn prefix(name: &str) -> Result<String, Fault> {
    let encoded = encode_dynamic_segment(name).map_err(|_| Fault("the endpoint name"))?;
    Ok(format!("{PREFIX}.{encoded}"))
}

async fn run(
    state: &RuntimeState,
    name: &str,
    activation: &Activation,
) -> Result<Response<Body>, Fault> {
    let prefix = prefix(name)?;
    let ready = match prepare(state, name, &prefix, activation).await? {
        Prepared::Answer(status, body) => return Ok(json_response(status, body)),
        Prepared::Ready(ready) => ready,
    };
    let key = ready.endpoint.api_key.as_deref();
    let outcome = match probe::probe(&state.host, &ready.endpoint, ready.timeout_seconds).await {
        Ok(outcome) => outcome,
        Err(ProbeError(message)) => return Ok(detail(&redact(message, key))),
    };

    let mut patch = ConfigPatch {
        values: endpoint_values(&prefix, &ready.endpoint, &outcome),
        unset: BTreeSet::new(),
        secrets: Vec::new(),
    };
    let key_name = format!("{prefix}.api_key");
    if let Some(new_key) = activation
        .api_key
        .as_ref()
        .filter(|new_key| !new_key.is_empty() && Some(*new_key) != ready.stored_key.as_ref())
    {
        if new_key.starts_with("$secret:") {
            return Ok(validation_error(
                "Secret references are not accepted as plaintext values",
                &key_name,
            ));
        }
        patch.secrets.push((
            key_name,
            SecretUpdate {
                plaintext: new_key.clone(),
                name: None,
                category: "general".to_owned(),
                description: None,
            },
        ));
    }

    let pool = state.hub().map_err(|_| Fault("the hub"))?;
    // Python anchors the write to the runtime snapshot it read before the probe ran.
    let token = deployment_token(&state.home);
    let Some(anchored) = active_state(pool, &token)
        .await
        .map_err(|_| Fault("the published state"))?
    else {
        return Ok(json_response(StatusCode::SERVICE_UNAVAILABLE, not_ready()));
    };
    if anchored.revision != activation.expected_revision {
        return Ok(write_failure(ConfigWriteError::Conflict {
            expected: activation.expected_revision,
            actual: anchored.revision,
        }));
    }
    let write = ConfigWrite {
        patch: &patch,
        expected_revision: activation.expected_revision,
        source: "user",
        allow_internal: false,
        namespace: None,
    };
    let store = SecretStore::new(Arc::clone(pool), state.home.clone());
    let committed = match config_write::commit(pool, &store, &write).await {
        Ok(committed) => committed,
        Err(error @ (ConfigWriteError::Conflict { .. } | ConfigWriteError::Exhausted)) => {
            return Ok(write_failure(error));
        }
        Err(ConfigWriteError::Invalid { message, key }) => {
            return Ok(match key {
                Some(key) if is_secret_reference_key(&key) => {
                    validation_error("Secret configuration value is invalid", &key)
                }
                Some(key) => validation_error(&message, &key),
                None => refusal(&message, Vec::new()),
            });
        }
        Err(_) => return Err(Fault("the write")),
    };

    let mut body = committed_body(state, state.context.get(), committed, |key| {
        public_policy(key).is_some()
    })
    .await;
    let provider = if ready.endpoint.wire_api == "responses" {
        "codex"
    } else {
        activation.protocol.as_str()
    };
    let diagnostics: Map<String, Value> = outcome
        .diagnostics
        .iter()
        .map(|(probe, message)| (probe.clone(), Value::from(message.as_str())))
        .collect();
    if let Value::Object(members) = &mut body {
        members.extend([
            ("endpoint".to_owned(), json!(name)),
            ("provider".to_owned(), json!(provider)),
            (
                "model".to_owned(),
                json!(format!("endpoint:{name}/{}", activation.model)),
            ),
            (
                "input_modalities".to_owned(),
                json!(outcome.input_modalities),
            ),
            ("probed_model".to_owned(), json!(outcome.probed_model)),
            ("probed_json".to_owned(), json!(outcome.probed_json)),
            ("probed_tools".to_owned(), json!(outcome.probed_tools)),
            ("probe_diagnostics".to_owned(), Value::Object(diagnostics)),
        ]);
    }
    Ok(json_response(StatusCode::OK, body))
}

/// A validated endpoint, ready to probe.
struct Ready {
    endpoint: ProbeEndpoint,
    timeout_seconds: f64,
    stored_key: Option<String>,
}

/// Where the steps before the probe end: with Python's answer, or ready to probe.
enum Prepared {
    Answer(StatusCode, Value),
    Ready(Box<Ready>),
}

/// The steps before the probe, which hold no connection once they end.
async fn prepare(
    state: &RuntimeState,
    name: &str,
    prefix: &str,
    activation: &Activation,
) -> Result<Prepared, Fault> {
    let pool = state.hub().map_err(|_| Fault("the hub"))?;
    let token = deployment_token(&state.home);
    let Some(active) = active_state(pool, &token)
        .await
        .map_err(|_| Fault("the published state"))?
    else {
        return Ok(Prepared::Answer(
            StatusCode::SERVICE_UNAVAILABLE,
            not_ready(),
        ));
    };
    // `ConfigSnapshot.desired_config` and `.desired_secret` read the desired bindings opened.
    let store = SecretStore::new(Arc::clone(pool), state.home.clone());
    let mut bindings = BTreeMap::new();
    for (key, binding) in &active.document.desired_bindings {
        let plaintext = open_binding(&store, &token, key, binding)
            .await
            .map_err(|_| Fault("a desired binding"))?
            .map(String::from_utf8)
            .transpose()
            .map_err(|_| Fault("a desired binding"))?;
        bindings.insert(
            key.clone(),
            Binding {
                reference: binding.reference.clone(),
                plaintext,
            },
        );
    }
    let stored_key = bindings
        .get(&format!("{prefix}.api_key"))
        .and_then(|binding| binding.plaintext.clone());
    let desired = desired_config(&StoredConfig {
        overrides: active
            .document
            .desired_overrides
            .iter()
            .map(|(key, value)| (key.clone(), Json::from(value)))
            .collect(),
        bindings,
    })
    .map_err(|_| Fault("the desired config"))?;
    let timeout_seconds = ["ai", "generation", "timeout_seconds"]
        .iter()
        .try_fold(&desired, |value, name| member(value, name))
        .and_then(|value| match value {
            Json::Float(number) => Some(*number),
            Json::Int(digits) => digits.parse().ok(),
            _ => None,
        })
        .ok_or(Fault("the desired timeout"))?;

    // `request.api_key or stored_api_key`.
    let api_key = activation
        .api_key
        .clone()
        .filter(|key| !key.is_empty())
        .or_else(|| stored_key.clone());
    if activation.wire_api == "responses" && api_key.as_deref().is_none_or(str::is_empty) {
        return Ok(Prepared::Answer(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": {"code": "validation_error", "path": ["api_key"], "message": "Generation endpoint API key is required"}}),
        ));
    }
    let api_base = match validated_api_base(name, activation, api_key.as_deref())? {
        Ok(api_base) => api_base,
        Err(message) => {
            return Ok(Prepared::Answer(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"detail": redact(message, api_key.as_deref())}),
            ));
        }
    };
    Ok(Prepared::Ready(Box::new(Ready {
        endpoint: ProbeEndpoint {
            name: name.to_owned(),
            protocol: activation.protocol.clone(),
            wire_api: activation.wire_api.clone(),
            api_base,
            model: activation.model.clone(),
            api_key,
            tool_chat: activation.tool_chat,
        },
        timeout_seconds,
        stored_key,
    })))
}

/// `GenerationEndpointConfig(...)` and then `GenerationConfig(endpoints={name: endpoint})`:
/// the validated `api_base`, or the joined messages of the first refusal.
fn validated_api_base(
    name: &str,
    activation: &Activation,
    api_key: Option<&str>,
) -> Result<Result<String, String>, Fault> {
    let endpoint = Json::Object(vec![
        ("protocol".into(), Json::Str(activation.protocol.clone())),
        ("wire_api".into(), Json::Str(activation.wire_api.clone())),
        ("api_base".into(), Json::Str(activation.api_base.clone())),
        (
            "api_key".into(),
            api_key.map_or(Json::Null, |key| Json::Str(key.to_owned())),
        ),
        ("model".into(), Json::Str(activation.model.clone())),
        ("tool_chat".into(), Json::Bool(activation.tool_chat)),
    ]);
    let refused = |error: ModelError| match error {
        ModelError::Invalid(message) => Ok(Err(message)),
        ModelError::UnknownModel(_) | ModelError::Unported { .. } => {
            Err(Fault("the endpoint validation"))
        }
    };
    let endpoint = match validate_model_messages(ENDPOINT_MODEL, &endpoint) {
        Ok(endpoint) => endpoint,
        Err(error) => return refused(error),
    };
    let api_base = match member(&endpoint, "api_base") {
        Some(Json::Str(api_base)) => api_base.clone(),
        _ => return Err(Fault("the endpoint validation")),
    };
    let generation = Json::Object(vec![(
        "endpoints".into(),
        Json::Object(vec![(name.to_owned(), endpoint)]),
    )]);
    match validate_model_messages(GENERATION_MODEL, &generation) {
        Ok(_) => Ok(Ok(api_base)),
        Err(error) => refused(error),
    }
}

/// The values the write stores, in Python's order.
fn endpoint_values(
    prefix: &str,
    endpoint: &ProbeEndpoint,
    outcome: &ProbeOutcome,
) -> Vec<(String, Json)> {
    [
        ("protocol", Json::Str(endpoint.protocol.clone())),
        ("wire_api", Json::Str(endpoint.wire_api.clone())),
        ("api_base", Json::Str(endpoint.api_base.clone())),
        ("model", Json::Str(endpoint.model.clone())),
        ("tool_chat", Json::Bool(endpoint.tool_chat)),
        ("probed_model", Json::Str(outcome.probed_model.clone())),
        (
            "input_modalities",
            Json::Array(
                outcome
                    .input_modalities
                    .iter()
                    .map(|modality| Json::Str(modality.clone()))
                    .collect(),
            ),
        ),
        ("probed_json", Json::Bool(outcome.probed_json)),
        (
            "probed_tools",
            outcome.probed_tools.map_or(Json::Null, Json::Bool),
        ),
    ]
    .into_iter()
    .map(|(field, value)| (format!("{prefix}.{field}"), value))
    .collect()
}

/// The last member `name` of an object, as a decoded mapping holds it.
fn member<'a>(value: &'a Json, name: &str) -> Option<&'a Json> {
    match value {
        Json::Object(entries) => entries
            .iter()
            .rev()
            .find_map(|(key, value)| (key == name).then_some(value)),
        _ => None,
    }
}

/// Endpoint-supplied text can echo the credential sent to it.
fn redact(message: String, api_key: Option<&str>) -> String {
    match api_key {
        Some(key) if !key.is_empty() => message.replace(key, "[REDACTED]"),
        _ => message,
    }
}

fn detail(message: &str) -> Response<Body> {
    json_response(StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": message}))
}

fn not_ready() -> Value {
    json!({"error": {"code": "runtime_unavailable", "message": "Configuration runtime is not ready", "path": [], "retryable": true}})
}

fn validation_error(message: &str, key: &str) -> Response<Body> {
    refusal(
        message,
        std::iter::once("values").chain(key.split('.')).collect(),
    )
}

fn refusal(message: &str, path: Vec<&str>) -> Response<Body> {
    json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({"error": {"code": "validation_error", "message": message, "path": path, "retryable": false}}),
    )
}

/// Compare mode: Python answered the activation, and this checks the answer without
/// probing.
pub(crate) async fn check_proxied(
    state: &RuntimeState,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    let Some(name) = endpoint_name(parts.uri.path()) else {
        return ProxiedCheck::Skipped;
    };
    let activation = match parse(parts.headers.get(CONTENT_TYPE), request) {
        Ok(activation) => activation,
        // FastAPI's own refusal lists the input, so only its status is compared.
        Err(failure) => {
            let expected = match failure {
                ParseFailure::Undecodable => StatusCode::BAD_REQUEST,
                ParseFailure::Invalid => StatusCode::UNPROCESSABLE_ENTITY,
            };
            return if status == expected {
                ProxiedCheck::Verified
            } else {
                ProxiedCheck::Mismatch("/status".into())
            };
        }
    };
    if !matches!(status, StatusCode::OK | StatusCode::UNPROCESSABLE_ENTITY) {
        return ProxiedCheck::Skipped;
    }
    let Ok(body) = serde_json::from_slice::<Value>(response) else {
        return ProxiedCheck::Mismatch(String::new());
    };
    let Ok(prefix) = prefix(&name) else {
        return ProxiedCheck::Skipped;
    };
    if status == StatusCode::OK {
        check_committed(state, &name, &prefix, &activation, &body).await
    } else {
        check_refusal(state, &name, &prefix, &activation, &body).await
    }
}

/// A 422: the steps before the probe, run against the state Python met, give the same
/// answer, or pass and leave the 422 to the probe or the write.
async fn check_refusal(
    state: &RuntimeState,
    name: &str,
    prefix: &str,
    activation: &Activation,
    body: &Value,
) -> ProxiedCheck {
    let Ok(pool) = state.hub() else {
        return ProxiedCheck::Skipped;
    };
    let Ok(client) = pool.get().await else {
        return ProxiedCheck::Skipped;
    };
    let revision = client
        .query_one("SELECT revision FROM config_state WHERE id = true", &[])
        .await
        .and_then(|row| row.try_get::<_, i64>(0));
    drop(client);
    if revision.ok() != Some(activation.expected_revision) {
        return ProxiedCheck::Skipped;
    }
    match prepare(state, name, prefix, activation).await {
        Ok(Prepared::Answer(StatusCode::UNPROCESSABLE_ENTITY, answer)) => {
            match first_difference(&answer, body, String::new()) {
                None => ProxiedCheck::Verified,
                // The pointer may name a member only Python's untrusted body has.
                Some(pointer) => ProxiedCheck::Mismatch(native_pointer(&answer, pointer)),
            }
        }
        Ok(Prepared::Answer(..)) => ProxiedCheck::Mismatch("/status".into()),
        Ok(Prepared::Ready(_)) | Err(_) => ProxiedCheck::Skipped,
    }
}

/// A 200: the stored rows hold the values the request and the reported evidence give, at
/// the reported revision.
async fn check_committed(
    state: &RuntimeState,
    name: &str,
    prefix: &str,
    activation: &Activation,
    body: &Value,
) -> ProxiedCheck {
    let Some(revision) = body["revision"].as_i64() else {
        return ProxiedCheck::Mismatch("/revision".into());
    };
    let new_key = activation.api_key.as_deref().filter(|key| !key.is_empty());
    let api_base = match validated_api_base(name, activation, new_key) {
        Ok(Ok(api_base)) => api_base,
        Ok(Err(_)) => return ProxiedCheck::Mismatch("/status".into()),
        Err(_) => return ProxiedCheck::Skipped,
    };
    let outcome = match reported_outcome(body) {
        Ok(outcome) => outcome,
        Err(pointer) => return ProxiedCheck::Mismatch(pointer.into()),
    };
    let endpoint = ProbeEndpoint {
        name: name.to_owned(),
        protocol: activation.protocol.clone(),
        wire_api: activation.wire_api.clone(),
        api_base,
        model: activation.model.clone(),
        api_key: None,
        tool_chat: activation.tool_chat,
    };
    let key_name = format!("{prefix}.api_key");
    let key_changed = body["changed_keys"]
        .as_array()
        .is_some_and(|keys| keys.iter().any(|key| key.as_str() == Some(&key_name)));
    let mut patch = ConfigPatch {
        values: endpoint_values(prefix, &endpoint, &outcome),
        unset: BTreeSet::new(),
        secrets: Vec::new(),
    };
    if key_changed {
        let Some(new_key) = new_key else {
            return ProxiedCheck::Mismatch("/changed_keys".into());
        };
        patch.secrets.push((
            key_name.clone(),
            SecretUpdate {
                plaintext: new_key.to_owned(),
                name: None,
                category: "general".to_owned(),
                description: None,
            },
        ));
    }
    let Ok(pool) = state.hub() else {
        return ProxiedCheck::Skipped;
    };
    let store = SecretStore::new(Arc::clone(pool), state.home.clone());
    let result: Result<ProxiedCheck, ConfigWriteError> = pool
        .read_snapshot(async |tx| {
            let snapshot = config_write::compare_snapshot(tx, &store).await?;
            if snapshot.revision != revision {
                return Ok(ProxiedCheck::Skipped);
            }
            for (key, value) in &patch.values {
                if !snapshot
                    .stored
                    .value(key)
                    .is_some_and(|stored| py_eq(stored, value))
                {
                    let field = key.rsplit('.').next().unwrap_or_default();
                    return Ok(ProxiedCheck::Mismatch(format!("/{field}")));
                }
            }
            if key_changed
                && snapshot
                    .stored
                    .bindings
                    .get(&key_name)
                    .and_then(|binding| binding.plaintext.as_deref())
                    != new_key
            {
                return Ok(ProxiedCheck::Mismatch("/changed_keys".into()));
            }
            compare_receipt(tx, body, &patch, activation.expected_revision, revision).await
        })
        .await;
    result.unwrap_or(ProxiedCheck::Skipped)
}

/// The probe evidence a 200 reports, or the pointer of the member that is malformed.
fn reported_outcome(body: &Value) -> Result<ProbeOutcome, &'static str> {
    let probed_model = body["probed_model"]
        .as_str()
        .ok_or("/probed_model")?
        .to_owned();
    let input_modalities = body["input_modalities"]
        .as_array()
        .and_then(|modalities| {
            modalities
                .iter()
                .map(|modality| modality.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or("/input_modalities")?;
    let probed_json = body["probed_json"].as_bool().ok_or("/probed_json")?;
    let probed_tools = match &body["probed_tools"] {
        Value::Null => None,
        Value::Bool(tools) => Some(*tools),
        _ => return Err("/probed_tools"),
    };
    Ok(ProbeOutcome {
        probed_model,
        input_modalities,
        probed_json,
        probed_tools,
        diagnostics: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::{boolean, unquote};
    use crate::json::Json;

    #[test]
    fn segments_decode_like_unquote() {
        assert_eq!(unquote("%63orpus"), "corpus");
        assert_eq!(unquote("a%2Fb"), "a/b");
        assert_eq!(unquote("100%"), "100%");
        assert_eq!(unquote("%zz%4"), "%zz%4");
        assert_eq!(unquote("%ff"), "\u{fffd}");
    }

    #[test]
    fn tool_chat_takes_pydantic_lax_booleans() {
        for (value, expected) in [
            (Json::Str("Off".into()), Some(false)),
            (Json::Str("T".into()), Some(true)),
            (Json::Float(1.0), Some(true)),
            (Json::Float(-0.0), Some(false)),
            (Json::Int("0".into()), Some(false)),
            (Json::Int("2".into()), None),
            (Json::Str(String::new()), None),
            (Json::Str(" true".into()), None),
            (Json::Null, None),
        ] {
            assert_eq!(boolean(&value), expected, "{value:?}");
        }
    }
}
