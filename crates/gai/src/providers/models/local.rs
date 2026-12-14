use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::panic;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, Method, header};
use serde_json::{Value, json};
use tokio::task::JoinSet;

use super::modalities_for_model;
use crate::AiState;
use crate::config::{AiConfigSnapshot, GenerationEndpoint};
use crate::host::{AiHost, HostRequest, HostResponse, HostTimeouts};
use crate::local_context::LocalContextRoute;
use crate::providers::list::{GENERIC_LOCAL_UNAVAILABLE_REASON, local_provider_label};

const NO_MODELS: &str = "No completion-capable models discovered";
const DISCOVERY_FAILED: &str = "Local model discovery failed";
const PROBE_FAILED: &str =
    "Tool-calling probe failed; re-activate the endpoint after enabling tool calling";
const VLLM_PROBE_FAILED: &str = "Tool-calling probe failed; start vLLM with --enable-auto-tool-choice --tool-call-parser <parser> (hermes for Qwen models), then re-activate the endpoint";
const CODEX_REQUIRED: &str = "Codex CLI is required to run local models in web chat";
const CODEX_UNHEALTHY: &str = "Codex runtime is unavailable";
const TIMEOUT: Duration = Duration::from_secs(10);

enum DiscoveryError {
    Request,
    Json,
}

/// One configured endpoint's discovery destination: its origin and, when that endpoint has a
/// key, its own Authorization value, marked sensitive. Every discovery request for the
/// endpoint goes through this pairing, so a key reaches only its own endpoint.
struct Origin<'a> {
    base: &'a str,
    auth: Option<HeaderValue>,
}

pub(super) struct Group {
    name: String,
    protocol: String,
    models: Vec<Value>,
    source: &'static str,
    error: Option<&'static str>,
    probed_tools: Option<bool>,
}

/// Discovers each Chat Completions endpoint of `config`'s `endpoints`, reading each
/// endpoint's key from the same snapshot that supplied its destination.
pub(super) async fn discover(
    ai: &Arc<AiState>,
    config: Option<&Arc<AiConfigSnapshot>>,
    endpoints: &[(String, GenerationEndpoint)],
) -> Vec<Group> {
    let mut jobs = JoinSet::new();
    for (index, (name, endpoint)) in endpoints.iter().enumerate() {
        if endpoint.wire_api == "chat-completions" {
            let (ai, config) = (Arc::clone(ai), config.cloned());
            let (name, endpoint) = (name.clone(), endpoint.clone());
            jobs.spawn(async move {
                let group = discover_group(&ai, config.as_deref(), name, endpoint).await;
                (index, group)
            });
        }
    }
    let mut groups = Vec::with_capacity(jobs.len());
    while let Some(group) = jobs.join_next().await {
        match group {
            Ok(group) => groups.push(group),
            Err(error) if error.is_panic() => panic::resume_unwind(error.into_panic()),
            Err(_) => {}
        }
    }
    groups.sort_unstable_by_key(|(index, _)| *index);
    groups.into_iter().map(|(_, group)| group).collect()
}

async fn discover_group(
    ai: &AiState,
    config: Option<&AiConfigSnapshot>,
    name: String,
    endpoint: GenerationEndpoint,
) -> Group {
    let machine = ai
        .local_store()
        .map_or("catalog", |store| store.machine_id.as_str());
    let route =
        LocalContextRoute::from_endpoint(machine, &name, &endpoint, &endpoint.model, None, None);
    let answer = match (route.as_ref(), endpoint_auth(ai, config, &name).await) {
        (Some(route), Ok(auth)) => {
            let base = route.api_base.as_str();
            let base = base.strip_suffix("/v1").unwrap_or(base);
            let origin = Origin {
                base: base.trim_end_matches('/'),
                auth,
            };
            discover_models(ai.host(), &origin, &endpoint).await
        }
        _ => Err(DiscoveryError::Request),
    };
    let checked = matches!(endpoint.protocol.as_str(), "lmstudio" | "ollama" | "vllm");
    let (mut models, source, mut error) = match answer {
        Ok(models) if !models.is_empty() || checked => (models, "live", None),
        Ok(models) => (models, "config", None),
        Err(_) => (Vec::new(), "config", Some(DISCOVERY_FAILED)),
    };
    let alias = default_target(&endpoint, &models);
    let alias_entry = alias.map(|target| {
        let modalities = models
            .iter()
            .find(|model| model.id == target)
            .and_then(|model| model.modalities.clone());
        let default = Model {
            id: endpoint.model.clone(),
            label: format!("Default ({})", endpoint.model),
            context_length: None,
            capabilities: None,
            modalities,
        };
        let mut entry = default.entry(&name);
        entry["value"] = json!(format!("endpoint:{name}"));
        entry["is_default"] = json!(true);
        (target, entry)
    });
    let mut ids = HashSet::new();
    models.retain(|model| ids.insert(model.id.clone()));
    let mut entries = Vec::with_capacity(models.len() + usize::from(alias_entry.is_some()));
    let mut observations = HashMap::new();
    let is_local = route.is_some_and(|route| route.is_local);
    entries.extend(alias_entry);
    entries.extend(models.into_iter().map(|model| {
        let entry = model.entry(&name);
        (model.id, entry)
    }));
    if is_local {
        for (model, entry) in &mut entries {
            if let Some(object) = entry.as_object_mut() {
                object.remove("context_length");
                object.remove("context_length_source");
            }
            if let Some(service) = ai.local_context() {
                let observation = match observations.entry(model.clone()) {
                    Entry::Occupied(slot) => slot.into_mut(),
                    Entry::Vacant(slot) => {
                        let observation = match LocalContextRoute::from_endpoint(
                            machine, &name, &endpoint, model, None, None,
                        ) {
                            Some(route) => service.get_observation(&route).await,
                            None => None,
                        };
                        slot.insert(observation)
                    }
                };
                if let Some(observation) = observation.as_ref() {
                    entry["context_observation"] = json!(observation);
                    if let Some(limit) = observation.effective_limit {
                        entry["context_length"] = json!(limit);
                        entry["context_length_source"] = json!("local_observation");
                    }
                }
            }
        }
    }
    if checked && entries.is_empty() && error.is_none() {
        error = Some(NO_MODELS);
    }
    Group {
        name,
        protocol: endpoint.protocol,
        models: entries.into_iter().map(|(_, entry)| entry).collect(),
        source,
        error,
        probed_tools: endpoint.probed_tools,
    }
}

fn default_target(endpoint: &GenerationEndpoint, models: &[Model]) -> Option<String> {
    let requested = endpoint.model.trim();
    match endpoint.protocol.as_str() {
        "vllm" if requested == "auto" => match models {
            [model] => Some(model.id.clone()),
            _ => None,
        },
        "openai-compatible" => Some(endpoint.model.clone()),
        _ => models
            .iter()
            .find(|model| model.id == requested)
            .map(|model| model.id.clone()),
    }
}

pub(super) fn project(groups: Vec<Group>, codex: &Value) -> Vec<Value> {
    let mut counts = HashMap::new();
    for group in &groups {
        *counts.entry(group.protocol.clone()).or_insert(0usize) += 1;
    }
    groups
        .into_iter()
        .map(|group| {
            let reason = if !matches!(group.protocol.as_str(), "lmstudio" | "ollama" | "vllm") {
                Some(GENERIC_LOCAL_UNAVAILABLE_REASON)
            } else if group.error.is_some() {
                group.error
            } else if group.models.is_empty() {
                Some(NO_MODELS)
            } else if group.probed_tools == Some(false) {
                Some(if group.protocol == "vllm" {
                    VLLM_PROBE_FAILED
                } else {
                    PROBE_FAILED
                })
            } else if codex["installed"].as_bool() != Some(true) {
                Some(CODEX_REQUIRED)
            } else if codex["available"].as_bool() != Some(true) {
                Some(codex["startup_error"].as_str().unwrap_or(CODEX_UNHEALTHY))
            } else {
                None
            };
            let available = reason.is_none();
            let label = local_provider_label(&group.protocol);
            let display = if counts[&group.protocol] > 1 {
                format!("{label} ({})", group.name)
            } else {
                label.to_owned()
            };
            let mut row = json!({
                "provider": format!("endpoint:{}", group.name),
                "available": available,
                "models": group.models,
                "source": group.source,
                "startup_error": group.error,
                "display_name": display,
                "provider_type": group.protocol,
                "installed": true,
                "deprecated": false,
                "deprecation_message": null,
                "supports_web_chat": available,
                "supports_agent_spawn": false,
                "unavailable_reason": reason,
            });
            if available {
                row["execution_provider"] = json!("codex");
            }
            row
        })
        .collect()
}

struct Model {
    id: String,
    label: String,
    context_length: Option<i64>,
    capabilities: Option<Value>,
    modalities: Option<Vec<String>>,
}

impl Model {
    fn entry(&self, endpoint: &str) -> Value {
        let mut entry = json!({
            "value": format!("endpoint:{endpoint}/{}", self.id),
            "label": self.label,
            "canonical_id": self.id,
            "input_modalities": self.modalities,
        });
        if let Some(length) = self.context_length {
            entry["context_length"] = json!(length);
            entry["context_length_source"] = json!("provider_reported");
        }
        if let Some(capabilities) = &self.capabilities {
            entry["capabilities"] = capabilities.clone();
        }
        entry
    }
}

/// The named endpoint's own sensitive Authorization value from `config`, or none when it has
/// no key. An unresolvable key refuses discovery instead of probing without it.
async fn endpoint_auth(
    ai: &AiState,
    config: Option<&AiConfigSnapshot>,
    name: &str,
) -> Result<Option<HeaderValue>, DiscoveryError> {
    let Some(config) = config else {
        return Ok(None);
    };
    let key = config
        .generation_endpoint_key(name, ai.secrets())
        .await
        .map_err(|_| DiscoveryError::Request)?;
    let Some(key) = key.filter(|key| !key.is_empty()) else {
        return Ok(None);
    };
    let mut auth =
        HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| DiscoveryError::Request)?;
    auth.set_sensitive(true);
    Ok(Some(auth))
}

async fn discover_models(
    host: &dyn AiHost,
    origin: &Origin<'_>,
    endpoint: &GenerationEndpoint,
) -> Result<Vec<Model>, DiscoveryError> {
    match endpoint.protocol.as_str() {
        "lmstudio" => {
            let list = read_json(host, origin, Method::GET, "/api/v1/models", None).await?;
            Ok(model_rows(&list)
                .filter_map(|row| lmstudio_model(endpoint, row))
                .collect())
        }
        "ollama" => ollama_models(host, origin, endpoint).await,
        "vllm" => {
            send(host, origin, Method::GET, "/health", None).await?;
            compatible_models(host, origin, endpoint, true).await
        }
        _ => compatible_models(host, origin, endpoint, false).await,
    }
}

fn lmstudio_model(endpoint: &GenerationEndpoint, row: &Value) -> Option<Model> {
    let kind = first_text(row, &["type", "model_type", "compatibility_type"])?.to_ascii_lowercase();
    if ["embedding", "rerank", "tts"]
        .iter()
        .any(|token| kind.contains(token))
    {
        return None;
    }
    let advertised = if kind.contains("vlm") {
        Some(&["text", "image"][..])
    } else if kind.contains("llm") || kind.contains("language") {
        Some(&["text"][..])
    } else if matches!(kind.as_str(), "gguf" | "mlx") {
        None
    } else {
        return None;
    };
    let id = first_text(row, &["id", "key", "model"])?;
    let label = first_text(row, &["display_name", "name", "id", "key"]).unwrap_or(id);
    Some(model(endpoint, row, id, label, advertised))
}

async fn compatible_models(
    host: &dyn AiHost,
    origin: &Origin<'_>,
    endpoint: &GenerationEndpoint,
    vllm: bool,
) -> Result<Vec<Model>, DiscoveryError> {
    let list = read_json(host, origin, Method::GET, "/v1/models", None).await?;
    Ok(model_rows(&list)
        .filter_map(|row| {
            let id = first_text(row, &["id", "model", "name"])?;
            let labels = if vllm {
                &["label", "name", "id"][..]
            } else {
                &["label", "name"][..]
            };
            let label = first_text(row, labels).unwrap_or(id);
            let mut entry = model(endpoint, row, id, label, None);
            if !vllm {
                entry.modalities = None;
            }
            Some(entry)
        })
        .collect())
}

async fn ollama_models(
    host: &dyn AiHost,
    origin: &Origin<'_>,
    endpoint: &GenerationEndpoint,
) -> Result<Vec<Model>, DiscoveryError> {
    let mut native = Vec::new();
    let mut seen = HashSet::new();
    let mut native_available = false;
    for path in ["/api/tags", "/api/ps"] {
        let list = match read_json(host, origin, Method::GET, path, None).await {
            Ok(list) => list,
            Err(DiscoveryError::Request) => continue,
            Err(error) => return Err(error),
        };
        native_available = true;
        for row in model_rows(&list) {
            if let Some(id) = first_text(row, &["model", "name"])
                && seen.insert(id.to_owned())
            {
                native.push((id.to_owned(), row.clone()));
            }
        }
    }
    if seen.insert(endpoint.model.clone()) {
        native.push((endpoint.model.clone(), json!({"name": endpoint.model})));
    }
    let mut eligible = Vec::new();
    let details =
        ollama_details_batch(host, origin, native.iter().map(|(id, _)| id.as_str())).await;
    for ((id, row), result) in native.into_iter().zip(details) {
        let details = match result {
            Ok(details) => details,
            Err(DiscoveryError::Request) => continue,
            Err(error) => return Err(error),
        };
        native_available = true;
        if let Some(advertised) = ollama_modalities(&details) {
            let mut combined = row.as_object().cloned().unwrap_or_default();
            if let Value::Object(details) = details {
                combined.extend(details);
            }
            let row = Value::Object(combined);
            let label = first_text(&row, &["name", "model"]).unwrap_or(&id);
            let mut entry = model(endpoint, &row, &id, label, Some(advertised));
            let details = &row["details"];
            let capabilities: serde_json::Map<String, Value> =
                ["family", "families", "parameter_size", "quantization_level"]
                    .into_iter()
                    .filter_map(|key| details.get(key).map(|value| (key.into(), value.clone())))
                    .collect();
            entry.capabilities = (!capabilities.is_empty()).then_some(Value::Object(capabilities));
            eligible.push(entry);
        }
    }
    if !eligible.is_empty() {
        return Ok(eligible);
    }
    let fallback = match compatible_models(host, origin, endpoint, false).await {
        Ok(models) => models,
        Err(DiscoveryError::Request) if native_available => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let details =
        ollama_details_batch(host, origin, fallback.iter().map(|model| model.id.as_str())).await;
    for (mut entry, result) in fallback.into_iter().zip(details) {
        let details = match result {
            Ok(details) => details,
            Err(DiscoveryError::Request) => continue,
            Err(error) => return Err(error),
        };
        if let Some(advertised) = ollama_modalities(&details) {
            entry.modalities = modalities(endpoint, &entry.id, Some(advertised));
            eligible.push(entry);
        }
    }
    Ok(eligible)
}

async fn ollama_details_batch<'a>(
    host: &dyn AiHost,
    origin: &Origin<'_>,
    mut ids: impl Iterator<Item = &'a str>,
) -> Vec<Result<Value, DiscoveryError>> {
    let fetch = |id| async move { Some(ollama_details(host, origin, id?).await) };
    let mut results = Vec::new();
    while let Some(first) = ids.next() {
        let (first, second, third, fourth) = tokio::join!(
            ollama_details(host, origin, first),
            fetch(ids.next()),
            fetch(ids.next()),
            fetch(ids.next()),
        );
        results.push(first);
        results.extend([second, third, fourth].into_iter().flatten());
    }
    results
}

async fn ollama_details(
    host: &dyn AiHost,
    origin: &Origin<'_>,
    id: &str,
) -> Result<Value, DiscoveryError> {
    read_json(
        host,
        origin,
        Method::POST,
        "/api/show",
        Some(json!({"model": id})),
    )
    .await
}

fn ollama_modalities(details: &Value) -> Option<&'static [&'static str]> {
    let capabilities = details["capabilities"].as_array()?;
    let has = |capability: &str| {
        capabilities.iter().any(|item| {
            item.as_str()
                .is_some_and(|value| value.eq_ignore_ascii_case(capability))
        })
    };
    if !has("completion") {
        return None;
    }
    Some(if has("vision") {
        &["text", "image"]
    } else {
        &["text"]
    })
}

fn model(
    endpoint: &GenerationEndpoint,
    row: &Value,
    id: &str,
    label: &str,
    advertised: Option<&[&str]>,
) -> Model {
    let capabilities = &row["capabilities"];
    Model {
        id: id.to_owned(),
        label: label.to_owned(),
        context_length: [
            "context_length",
            "max_context_length",
            "max_model_len",
            "context_window",
            "max_context_window",
            "ctx_length",
            "num_ctx",
        ]
        .into_iter()
        .find_map(|key| {
            row[key].as_i64().filter(|value| *value > 0).or_else(|| {
                let digits = row[key].as_str()?;
                if digits.bytes().all(|byte| byte.is_ascii_digit()) {
                    digits.parse().ok()
                } else {
                    None
                }
            })
        }),
        capabilities: (capabilities.is_object() || capabilities.is_array())
            .then(|| capabilities.clone()),
        modalities: modalities(endpoint, id, advertised),
    }
}

fn modalities(
    endpoint: &GenerationEndpoint,
    id: &str,
    advertised: Option<&[&str]>,
) -> Option<Vec<String>> {
    modalities_for_model(endpoint, id)
        .map(<[String]>::to_vec)
        .or_else(|| {
            advertised.map(|values| values.iter().map(|value| (*value).to_owned()).collect())
        })
}

fn model_rows(list: &Value) -> impl Iterator<Item = &Value> {
    list["models"]
        .as_array()
        .or_else(|| list["data"].as_array())
        .into_iter()
        .flatten()
        .filter(|row| row.is_object())
}

fn first_text<'a>(row: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| row[*key].as_str().map(str::trim).filter(|s| !s.is_empty()))
}

async fn read_json(
    host: &dyn AiHost,
    origin: &Origin<'_>,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value, DiscoveryError> {
    let response = send(host, origin, method, path, body).await?;
    serde_json::from_slice(&response.body).map_err(|_| DiscoveryError::Json)
}

async fn send(
    host: &dyn AiHost,
    origin: &Origin<'_>,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<HostResponse, DiscoveryError> {
    let mut headers = HeaderMap::new();
    if let Some(auth) = &origin.auth {
        headers.insert(header::AUTHORIZATION, auth.clone());
    }
    let body = match body {
        Some(body) => {
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            serde_json::to_vec(&body).map_err(|_| DiscoveryError::Json)?
        }
        None => Vec::new(),
    };
    let response = host
        .send(HostRequest {
            method,
            url: format!("{}{path}", origin.base),
            headers,
            body: body.into(),
            timeouts: HostTimeouts {
                connect: TIMEOUT,
                read: TIMEOUT,
            },
        })
        .await
        .map_err(|_| DiscoveryError::Request)?;
    response
        .status
        .is_success()
        .then_some(response)
        .ok_or(DiscoveryError::Request)
}
