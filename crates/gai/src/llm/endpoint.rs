//! Named generation endpoint adapters: Python `llm/local.py` (`LocalLLMProvider`),
//! `llm/local_provider_adapters.py` and the vLLM served-model resolution of
//! `agents/local_model.py:409-482`. Local-context refresh (local.py:102-134) is not here.

use std::sync::Arc;
use std::time::Duration;

use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, Method};
use bytes::Bytes;
use gobby_core::ai::generation::ChatMessage;
use gobby_core::ai_types::AiError;
use gobby_runtime::pystr::{isspace, lower, strip};
use serde_json::{Map, Value, json};

use super::candidates::{Attempt, py_str};
use super::chat::{ChatBinding, ChatCompletion, ManagedChatRun};
use super::endpoint_chat::run_endpoint_tool_loop;
use super::generation::{
    CapabilityUnavailable, GenerationError, GenerationFailure, GenerationFormat,
    JsonExhaustionKind, TextGenerationRequest, TextResult, cancellation_requested,
};
use super::images::{PreparedImage, prepare_image_inputs};
use crate::AiState;
use crate::config::{AiConfigSnapshot, GenerationEndpoint};
use crate::host::{
    AiHost, GenerationTransportError, HostRequest, HostResponse, HostTimeouts, TransportError,
};
use crate::registry::CapabilityBinding;

/// The OpenAI client's connect and read timeouts (local_provider_adapters.py:35-47).
const OPENAI_TIMEOUTS: HostTimeouts = HostTimeouts {
    connect: Duration::from_secs(5),
    read: Duration::from_secs(120),
};
/// httpx `timeout=300.0` on the LM Studio and Ollama chat POSTs (:385, :457).
const NATIVE_CHAT_TIMEOUTS: HostTimeouts = HostTimeouts {
    connect: Duration::from_secs(300),
    read: Duration::from_secs(300),
};
/// httpx `timeout=10.0` on the vLLM model list (agents/local_model.py:436-441).
const VLLM_MODELS_TIMEOUTS: HostTimeouts = HostTimeouts {
    connect: Duration::from_secs(10),
    read: Duration::from_secs(10),
};
/// The default system prompt every endpoint adapter sends.
const DEFAULT_SYSTEM_PROMPT: &str = "You are a helpful assistant.";
/// `max_tokens or 8000` (local_provider_adapters.py:285, :384).
const DEFAULT_MAX_TOKENS: u64 = 8000;
/// `_CLOUD_MODEL_ALIASES` (llm/local.py:29-46).
const CLOUD_MODEL_ALIASES: [&str; 12] = [
    "haiku",
    "sonnet",
    "opus",
    "fable",
    "gpt-4o",
    "gpt-4o-mini",
    "gpt-5",
    "gpt-5-mini",
    "o1",
    "o3",
    "o3-mini",
    "o4-mini",
];
const VLLM_AUTO_MODEL: &str = "auto";

fn failed(message: &str) -> GenerationFailure {
    GenerationError::Failed(message.to_owned()).into()
}

fn endpoint_name(binding: &CapabilityBinding) -> Option<&str> {
    binding
        .metadata
        .get("endpoint")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .or_else(|| binding.provider.strip_prefix("endpoint:"))
}

pub(super) fn check_authority(
    state: &AiState,
    config: &AiConfigSnapshot,
    binding: &CapabilityBinding,
) -> Result<(), GenerationError> {
    if let Some(name) = endpoint_name(binding)
        && !state.host().allows_generation(config, name)
    {
        return Err(unavailable(name));
    }
    Ok(())
}

fn unavailable(name: &str) -> GenerationError {
    GenerationError::Unavailable(CapabilityUnavailable {
        provider: Some(format!("endpoint:{name}")),
        model: None,
        reason: Some("Generation endpoint has no active transport grant".into()),
    })
}

/// Resolve an authorized OpenAI-compatible exchange for one managed chat run.
pub(super) async fn chat(
    state: Arc<AiState>,
    config: Arc<AiConfigSnapshot>,
    run: &ManagedChatRun,
    selected: ChatBinding,
) -> Result<ChatCompletion, GenerationError> {
    let failed = || GenerationError::Failed("OpenAI tool chat exchange failed".into());
    check_authority(&state, &config, &selected.binding)?;
    let name = endpoint_name(&selected.binding)
        .ok_or_else(failed)?
        .to_owned();
    let endpoint = config
        .generation_endpoints()
        .remove(&name)
        .ok_or_else(failed)?;
    let key = config
        .generation_endpoint_key(&name, state.secrets())
        .await
        .map_err(|_| failed())?;
    let auth = bearer(key.as_deref()).map_err(|_| failed())?;
    let has_key = key.is_some();
    drop(key);
    let requested = resolve_model(Some(&selected.model), &endpoint.model);
    let (base, model) = if endpoint.protocol == "vllm" {
        let exchange = EndpointExchange {
            host: state.host(),
            config: &config,
            name: &name,
            has_key,
        };
        let model = served_model(&exchange, &endpoint.api_base, auth.as_ref(), &requested)
            .await
            .map_err(|_| failed())?;
        (format!("{}/v1", vllm_origin(&endpoint.api_base)), model)
    } else {
        (endpoint.api_base, requested)
    };
    let url = format!("{}/chat/completions", base.trim_end_matches('/'));
    let headers = json_headers(auth.as_ref());
    let deadline = run.deadline;
    let cancelled = run.cancelled.clone();
    let effort = selected.reasoning_effort.clone();
    let send = move |mut payload: Value| {
        let state = state.clone();
        let config = config.clone();
        let name = name.clone();
        let url = url.clone();
        let headers = headers.clone();
        let cancelled = cancelled.clone();
        if let Some(effort) = &effort {
            payload["reasoning_effort"] = json!(effort);
        }
        async move {
            let transport_error = || AiError::TransportFailure {
                status: None,
                body: None,
                source: "OpenAI tool chat exchange failed".into(),
                timeout: false,
            };
            let exchange = EndpointExchange {
                host: state.host(),
                config: &config,
                name: &name,
                has_key,
            };
            let body = json_body(&payload).map_err(|_| transport_error())?;
            let response = tokio::select! {
                biased;
                () = cancellation_requested(cancelled) => return Err(transport_error()),
                result = tokio::time::timeout_at(
                    deadline.into(), exchange.send(Method::POST, url, headers, body, OPENAI_TIMEOUTS),
                ) => result.map_err(|_| transport_error())?.and_then(success)
                    .map_err(|_| transport_error())?,
            };
            serde_json::from_slice(&response.body).map_err(|_| transport_error())
        }
    };
    let messages = vec![
        ChatMessage::system(
            run.request
                .system_prompt
                .as_deref()
                .unwrap_or(DEFAULT_SYSTEM_PROMPT),
        ),
        ChatMessage::user(run.request.prompt.as_str()),
    ];
    let outcome = run_endpoint_tool_loop(
        send,
        model.clone(),
        run.executor.clone(),
        messages,
        run.limits,
        Some(usize::try_from(DEFAULT_MAX_TOKENS).map_err(|_| failed())?),
    )
    .await
    .map_err(|_| failed())?;
    let usage = if let Some(usage) = outcome.total_usage {
        serde_json::to_value(usage)
            .map_err(|_| failed())?
            .as_object()
            .cloned()
    } else {
        None
    };
    Ok(ChatCompletion {
        text: outcome.content.unwrap_or_default(),
        model: outcome.observability.model.unwrap_or(model),
        tool_use_count: outcome.observability.tool_call_count,
        turns: outcome.observability.turns,
        tools: Default::default(),
        adapter_style: selected.binding.adapter_style.value().into(),
        stop_reason: Some(outcome.stop_reason.as_str().into()),
        usage,
        applied_reasoning_effort: selected.reasoning_effort,
    })
}

/// `LocalLLMProvider.generate_text_result` (llm/local.py:195-217) for one endpoint binding.
pub(super) async fn generate(
    state: &AiState,
    config: &AiConfigSnapshot,
    binding: &CapabilityBinding,
    request: &TextGenerationRequest,
    attempt: &Attempt,
    format: GenerationFormat,
) -> Result<TextResult, GenerationFailure> {
    let init_failure = || {
        GenerationError::Failed(format!(
            "Failed to initialize text_generate adapter for provider {}",
            gobby_runtime::pystr::repr(&binding.provider)
        ))
    };
    let name = endpoint_name(binding).ok_or_else(init_failure)?;
    let endpoint = config
        .generation_endpoints()
        .remove(name)
        .ok_or_else(init_failure)?;
    let protocol = Protocol::of(&endpoint.protocol).ok_or_else(init_failure)?;
    if endpoint.api_base.is_empty() || endpoint.model.is_empty() {
        return Err(init_failure().into());
    }
    // The key is read here, placed only into sensitive Authorization headers and hashed
    // for the local-context identity, then dropped.
    let key = config
        .generation_endpoint_key(name, state.secrets())
        .await
        .map_err(|_| failed("generation endpoint credential is unavailable"))?;
    let auth = bearer(key.as_deref())?;
    let credential = key
        .as_deref()
        .and_then(crate::local_context::LocalContextCredential::from_key);
    let exchange = EndpointExchange {
        host: state.host(),
        config,
        name,
        has_key: key.is_some(),
    };
    drop(key);

    let requested = resolve_model(attempt.model.as_deref(), &endpoint.model);
    let model = if protocol == Protocol::Vllm {
        served_model(&exchange, &endpoint.api_base, auth.as_ref(), &requested).await?
    } else {
        requested
    };
    if let (Some(store), Some(service)) = (state.local_store(), state.local_context())
        && let Some(route) = crate::local_context::LocalContextRoute::from_endpoint(
            &store.machine_id,
            name,
            &endpoint,
            &model,
            None,
            credential.as_ref(),
        )
        && route.is_local
    {
        service.refresh(route).await;
    }
    let images = match request.images.as_deref() {
        Some(images) if !images.is_empty() => prepare_image_inputs(images).await?,
        _ => Vec::new(),
    };
    let chat = Chat {
        prompt: &request.prompt,
        system_prompt: request
            .system_prompt
            .as_deref()
            .filter(|system| !system.is_empty())
            .unwrap_or(match format {
                GenerationFormat::Text => DEFAULT_SYSTEM_PROMPT,
                GenerationFormat::Json => "You are a helpful assistant. Respond with valid JSON.",
            }),
        model: &model,
        max_tokens: request.max_tokens,
        images: &images,
    };
    match protocol {
        Protocol::OpenaiCompatible | Protocol::Vllm => {
            let base = if protocol == Protocol::Vllm {
                format!("{}/v1", vllm_origin(&endpoint.api_base))
            } else {
                endpoint.api_base.clone()
            };
            openai_chat(&exchange, &base, auth.as_ref(), &chat, attempt, format).await
        }
        Protocol::Lmstudio => lmstudio_chat(&exchange, &endpoint, auth.as_ref(), &chat).await,
        Protocol::Ollama => ollama_chat(&exchange, &endpoint, &chat).await,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Protocol {
    OpenaiCompatible,
    Vllm,
    Lmstudio,
    Ollama,
}

impl Protocol {
    /// `create_local_provider_adapter` (local_provider_adapters.py:87-97).
    fn of(protocol: &str) -> Option<Protocol> {
        Some(match protocol {
            "openai-compatible" => Protocol::OpenaiCompatible,
            "vllm" => Protocol::Vllm,
            "lmstudio" => Protocol::Lmstudio,
            "ollama" => Protocol::Ollama,
            _ => return None,
        })
    }
}

struct Chat<'a> {
    prompt: &'a str,
    system_prompt: &'a str,
    model: &'a str,
    max_tokens: Option<u64>,
    images: &'a [PreparedImage],
}

/// `_resolve_model` (llm/local.py:140-157): a cloud alias falls back to the endpoint model.
fn resolve_model(model: Option<&str>, default: &str) -> String {
    match model {
        Some(model) if !CLOUD_MODEL_ALIASES.contains(&lower(model).as_str()) => model.to_owned(),
        _ => default.to_owned(),
    }
}

/// `Authorization: Bearer <key>` for a non-empty key (local_provider_adapters.py:169-173,
/// agents/local_model.py:76-80), marked sensitive so no formatter prints it.
fn bearer(key: Option<&str>) -> Result<Option<HeaderValue>, GenerationFailure> {
    let Some(key) = key.filter(|key| !key.is_empty()) else {
        return Ok(None);
    };
    let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
        .map_err(|_| failed("generation endpoint credential is not a valid header value"))?;
    value.set_sensitive(true);
    Ok(Some(value))
}

fn json_headers(auth: Option<&HeaderValue>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(auth) = auth {
        headers.insert(AUTHORIZATION, auth.clone());
    }
    headers
}

struct EndpointExchange<'a> {
    host: &'a dyn AiHost,
    config: &'a AiConfigSnapshot,
    name: &'a str,
    has_key: bool,
}

impl EndpointExchange<'_> {
    async fn send(
        &self,
        method: Method,
        url: String,
        headers: HeaderMap,
        body: Bytes,
        timeouts: HostTimeouts,
    ) -> Result<HostResponse, GenerationFailure> {
        let request = HostRequest {
            method,
            url,
            headers,
            body,
            timeouts,
        };
        self.host
            .send_generation(self.config, self.name, self.has_key, request)
            .await
            .map_err(|error| {
                let message = match error {
                    GenerationTransportError::AuthorityRefused => {
                        return unavailable(self.name).into();
                    }
                    GenerationTransportError::Hop(TransportError::Timeout) => "Request timed out.",
                    GenerationTransportError::Hop(TransportError::Connect(_)) => {
                        "Connection error."
                    }
                    GenerationTransportError::Hop(TransportError::Other(_)) => "Transport error.",
                };
                GenerationFailure::classified(
                    GenerationError::Failed(message.into()),
                    JsonExhaustionKind::Retryable,
                )
            })
    }
}

fn json_body(payload: &Value) -> Result<Bytes, GenerationFailure> {
    serde_json::to_vec(payload)
        .map(Bytes::from)
        .map_err(|_| failed("generation payload did not serialize"))
}

/// A non-2xx status fails the attempt; the response body, which may echo request material,
/// is never read into any message.
fn success(response: HostResponse) -> Result<HostResponse, GenerationFailure> {
    if response.status.is_success() {
        return Ok(response);
    }
    Err(GenerationError::Failed(format!(
        "endpoint returned HTTP {}",
        response.status.as_u16()
    ))
    .into())
}

/// `OpenAICompatibleLocalProviderAdapter.generate_text_result` (:248-295).
async fn openai_chat(
    exchange: &EndpointExchange<'_>,
    base: &str,
    auth: Option<&HeaderValue>,
    chat: &Chat<'_>,
    attempt: &Attempt,
    format: GenerationFormat,
) -> Result<TextResult, GenerationFailure> {
    let user_content = if chat.images.is_empty() {
        json!(chat.prompt)
    } else {
        let mut parts: Vec<Value> = chat
            .images
            .iter()
            .map(|image| json!({"type": "image_url", "image_url": {"url": image.data_url}}))
            .collect();
        parts.push(json!({"type": "text", "text": chat.prompt}));
        Value::Array(parts)
    };
    let mut payload = json!({
        "model": chat.model,
        "messages": [
            {"role": "system", "content": chat.system_prompt},
            {"role": "user", "content": user_content},
        ],
        "max_tokens": chat.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
    });
    if let Some(effort) = attempt
        .reasoning_effort
        .as_deref()
        .filter(|effort| *effort != "auto")
    {
        payload["reasoning_effort"] = json!(effort);
    }
    if format == GenerationFormat::Json {
        payload["response_format"] = json!({"type": "json_object"});
    }
    let url = format!("{}/chat/completions", base.trim_end_matches('/'));
    let response = exchange
        .send(
            Method::POST,
            url,
            json_headers(auth),
            json_body(&payload)?,
            OPENAI_TIMEOUTS,
        )
        .await
        .and_then(success)?;
    let data: Value = serde_json::from_slice(&response.body)
        .map_err(|_| failed("OpenAI-compatible endpoint returned invalid JSON"))?;
    let content = data["choices"][0]["message"]["content"]
        .as_str()
        .filter(|content| content.chars().any(|c| !isspace(c)))
        .ok_or_else(|| failed("OpenAI-compatible provider returned blank content"))?;
    Ok(TextResult {
        text: content.to_owned(),
        usage: data.get("usage").and_then(integer_fields),
    })
}

/// `_usage_dict` (:100-115): the usage object's integer fields.
fn integer_fields(usage: &Value) -> Option<Map<String, Value>> {
    let Value::Object(fields) = usage else {
        return None;
    };
    let usage: Map<String, Value> = fields
        .iter()
        .filter(|(_, value)| value.is_i64() || value.is_u64())
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (!usage.is_empty()).then_some(usage)
}

/// `LMStudioLocalProviderAdapter.generate_text_result` and `_post_chat` (:357-421).
async fn lmstudio_chat(
    exchange: &EndpointExchange<'_>,
    endpoint: &GenerationEndpoint,
    auth: Option<&HeaderValue>,
    chat: &Chat<'_>,
) -> Result<TextResult, GenerationFailure> {
    let input = if chat.images.is_empty() {
        json!(chat.prompt)
    } else {
        let mut parts: Vec<Value> = chat
            .images
            .iter()
            .map(|image| json!({"type": "image", "data_url": image.data_url}))
            .collect();
        parts.push(json!({"type": "message", "content": chat.prompt}));
        Value::Array(parts)
    };
    let payload = json!({
        "model": chat.model,
        "input": input,
        "system_prompt": chat.system_prompt,
        "stream": false,
        "store": false,
        "max_output_tokens": chat.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
    });
    let url = format!("{}/api/v1/chat", origin(&endpoint.api_base));
    let data = native_chat(exchange, url, json_headers(auth), &payload, "LM Studio").await?;
    let usage = token_usage(
        data.get("stats").filter(|stats| stats.is_object()),
        "input_tokens",
        "total_output_tokens",
    );
    Ok(TextResult {
        text: lmstudio_text(&data),
        usage,
    })
}

/// `OllamaLocalProviderAdapter.generate_text_result` and `_post_chat` (:435-493). The chat
/// POST carries no configured key.
async fn ollama_chat(
    exchange: &EndpointExchange<'_>,
    endpoint: &GenerationEndpoint,
    chat: &Chat<'_>,
) -> Result<TextResult, GenerationFailure> {
    // `_ollama_chat_payload` (:513-539).
    let mut user = json!({"role": "user", "content": chat.prompt});
    if !chat.images.is_empty() {
        user["images"] = chat
            .images
            .iter()
            .map(|image| Value::String(image.encoded.clone()))
            .collect();
    }
    let mut payload = json!({
        "model": chat.model,
        "messages": [{"role": "system", "content": chat.system_prompt}, user],
        "stream": false,
        "keep_alive": -1,
    });
    if let Some(max_tokens) = chat.max_tokens.filter(|tokens| *tokens > 0) {
        payload["options"] = json!({"num_predict": max_tokens});
    }
    let url = format!("{}/api/chat", origin(&endpoint.api_base));
    let data = native_chat(exchange, url, json_headers(None), &payload, "Ollama").await?;
    let usage = token_usage(Some(&data), "prompt_eval_count", "eval_count");
    let text = data["message"]["content"]
        .as_str()
        .or_else(|| data["response"].as_str())
        .unwrap_or_default()
        .to_owned();
    Ok(TextResult { text, usage })
}

/// The shared `_post_chat` shape: `raise_for_status`, `response.json()` and the object check.
/// Both refusals after the status are Python `ValueError`s.
async fn native_chat(
    exchange: &EndpointExchange<'_>,
    url: String,
    headers: HeaderMap,
    payload: &Value,
    label: &str,
) -> Result<Value, GenerationFailure> {
    let response = exchange
        .send(
            Method::POST,
            url,
            headers,
            json_body(payload)?,
            NATIVE_CHAT_TIMEOUTS,
        )
        .await
        .and_then(success)?;
    match serde_json::from_slice::<Value>(&response.body) {
        Ok(data @ Value::Object(_)) => Ok(data),
        Ok(_) => {
            Err(GenerationError::Rejected(format!("{label} returned a non-object response")).into())
        }
        Err(error) => Err(GenerationError::Rejected(error.to_string()).into()),
    }
}

/// `_lmstudio_usage` (:192-208) and `_ollama_usage` (:176-189).
fn token_usage(
    source: Option<&Value>,
    prompt: &str,
    completion: &str,
) -> Option<Map<String, Value>> {
    let source = source?;
    let prompt = source.get(prompt).and_then(Value::as_i64);
    let completion = source.get(completion).and_then(Value::as_i64);
    if prompt.is_none() && completion.is_none() {
        return None;
    }
    let mut usage = Map::new();
    if let Some(prompt) = prompt {
        usage.insert("prompt_tokens".into(), json!(prompt));
    }
    if let Some(completion) = completion {
        usage.insert("completion_tokens".into(), json!(completion));
    }
    let total = prompt
        .unwrap_or_default()
        .saturating_add(completion.unwrap_or_default());
    usage.insert("total_tokens".into(), json!(total));
    Some(usage)
}

/// `_lmstudio_text` (:496-510).
fn lmstudio_text(data: &Value) -> String {
    if let Some(output) = data.get("output").and_then(Value::as_array) {
        return output
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
            .map(|item| match item.get("content") {
                Some(content) if truthy(content) => py_str(content),
                _ => String::new(),
            })
            .collect();
    }
    ["content", "text", "response"]
        .iter()
        .find_map(|key| data.get(*key).and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// `_origin` (local_provider_adapters.py:161-166): scheme and netloc of the base.
fn origin(api_base: &str) -> String {
    let normalized = api_base.trim_end_matches('/');
    if let Some((scheme, rest)) = normalized.split_once("://") {
        let netloc = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if !scheme.is_empty() && !netloc.is_empty() {
            return format!("{}://{netloc}", scheme.to_ascii_lowercase());
        }
    }
    normalized.to_owned()
}

/// `_vllm_origin` (providers/capabilities/local_context_vllm.py:52-60).
pub(crate) fn vllm_origin(api_base: &str) -> String {
    let base = strip(api_base).trim_end_matches('/');
    match base.strip_suffix("/v1") {
        Some(base) => base.trim_end_matches('/').to_owned(),
        None => base.to_owned(),
    }
}

/// `resolve_vllm_served_model` (agents/local_model.py:417-482): one `GET {origin}/v1/models`,
/// then `auto` takes the single served model and an explicit model must be served.
async fn served_model(
    exchange: &EndpointExchange<'_>,
    api_base: &str,
    auth: Option<&HeaderValue>,
    requested: &str,
) -> Result<String, GenerationFailure> {
    let url = format!("{}/v1/models", vllm_origin(api_base));
    let response = exchange
        .send(
            Method::GET,
            url,
            json_headers(auth),
            Bytes::new(),
            VLLM_MODELS_TIMEOUTS,
        )
        .await
        .and_then(success)?;
    let catalog: Value = serde_json::from_slice(&response.body)
        .map_err(|_| failed("vLLM endpoint returned invalid model catalog JSON"))?;
    let served = served_model_ids(&catalog);
    let requested = strip(requested);
    if requested == VLLM_AUTO_MODEL {
        return match served.as_slice() {
            [only] => Ok(only.clone()),
            _ => Err(failed("model: auto requires exactly one served vLLM model")),
        };
    }
    if served.iter().any(|model| model == requested) {
        return Ok(requested.to_owned());
    }
    Err(failed("vLLM endpoint does not serve the requested model"))
}

/// `parse_vllm_served_records(...).model_ids()` (local_context_vllm.py:41-49, :86-128).
pub(super) fn served_model_ids(catalog: &Value) -> Vec<String> {
    let records = catalog
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| catalog.get("models").and_then(Value::as_array));
    let mut ids: Vec<String> = Vec::new();
    for record in records.into_iter().flatten() {
        let id = ["id", "model", "name"].iter().find_map(|key| {
            record
                .get(*key)
                .and_then(Value::as_str)
                .map(strip)
                .filter(|id| !id.is_empty())
        });
        if let Some(id) = id
            && !ids.iter().any(|known| known == id)
        {
            ids.push(id.to_owned());
        }
    }
    ids
}
