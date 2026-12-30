//! Makes a configured generation endpoint ready for a provider CLI that talks to it directly:
//! `ensure_local_model` and `refresh_local_model_context` (agents/local_model.py).

use std::collections::BTreeMap;
use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::sync::LazyLock;
use std::time::Duration;

use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, Method};
use bytes::Bytes;
use gobby_core::bootstrap::is_loopback_host;
use gobby_core::route_family::BoxFut;
use gobby_runtime::probe::ProbeEndpoint;
use gobby_runtime::probe::codex::{KEY_VARIABLE, config_overrides};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::timeout;
use url::Url;

use super::candidates::parse_endpoint_model_selector;
use super::endpoint::{served_model_ids, vllm_origin};
use crate::AiState;
use crate::config::{AiConfigSnapshot, GenerationEndpoint};
use crate::host::{AiHost, HostRequest, HostTimeouts};
use crate::local_context::{LocalContextCredential, LocalContextRoute};

/// Selects the model that a server has loaded.
const AUTO: &str = "auto";
const LIST_LIMIT: Duration = Duration::from_secs(10);
const LM_STUDIO_LIST_LIMIT: Duration = Duration::from_secs(15);
const LM_STUDIO_UNLOAD_LIMIT: Duration = Duration::from_secs(30);
const LOAD_LIMIT: Duration = Duration::from_secs(300);

/// One for the whole process, so that identities can be compared.
static KEYS: LazyLock<RandomState> = LazyLock::new(RandomState::new);

pub const REMOVED: &str = "Model 'local' has been removed; replace it with 'endpoint:<name>'";
pub const SELECTOR: &str = "The generation endpoint selector is not valid";
pub const UNKNOWN: &str = "The generation endpoint is not configured";
pub const RESPONSES: &str = "Responses generation endpoints require provider='codex'";
pub const GENERIC_AUTO: &str = "model: auto requires an endpoint that lists its loaded models";
pub const ADDRESS: &str = "The generation endpoint's address is refused";
pub const MODEL_NAME: &str = "The model's name is refused";
pub const CREDENTIAL: &str = "The generation endpoint's credential is unavailable";
pub const UNREACHABLE: &str = "The generation endpoint did not answer";
pub const REJECTED: &str = "The generation endpoint refused the request";
pub const CATALOGUE: &str = "The generation endpoint returned an invalid model catalogue";
pub const NOTHING_LOADED: &str = "model: auto requires a loaded model";
pub const NOT_ONE_SERVED: &str = "model: auto requires exactly one served vLLM model";
pub const NOT_SERVED: &str = "The generation endpoint does not serve the requested model";
pub const BUSY: &str = "Cannot swap the local model while local agents are still active";
pub const CODEX_PROTOCOL: &str = "Codex cannot use this generation endpoint's protocol";

/// The reason of another machine's failed lookup. A text that `loaded_model` does not give is
/// replaced.
pub fn lookup_reason(text: &str) -> &'static str {
    [
        NOTHING_LOADED,
        NOT_ONE_SERVED,
        GENERIC_AUTO,
        MODEL_NAME,
        CREDENTIAL,
        UNREACHABLE,
        REJECTED,
        CATALOGUE,
    ]
    .into_iter()
    .find(|known| *known == text)
    .unwrap_or("model: auto was not answered")
}

/// Tells one configuration of an endpoint from another in this process. It covers the name, the
/// base URL, the protocols and the key's binding, and is never written anywhere.
#[derive(Clone, PartialEq, Eq)]
pub struct EndpointIdentity(u64);

impl EndpointIdentity {
    pub fn value(&self) -> u64 {
        self.0
    }
}

impl fmt::Debug for EndpointIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("EndpointIdentity")
    }
}

/// An endpoint whose model is available, as one configuration snapshot describes it.
#[derive(Clone)]
pub struct PreparedEndpoint {
    /// The model the server knows, never a selector and never `auto`.
    pub model: String,
    pub api_base: String,
    pub key: Option<String>,
    /// The observed local route, for a server on this machine.
    pub route: Option<LocalContextRoute>,
    pub identity: EndpointIdentity,
}

impl PreparedEndpoint {
    /// The route as Python stores it in a session variable, without the key.
    pub fn stored_route(&self) -> Option<Value> {
        self.route.as_ref().map(stored_route)
    }
}

fn stored_route(route: &LocalContextRoute) -> Value {
    json!({
        "machine_id": route.machine_id,
        "endpoint_id": route.endpoint_id,
        "configuration_fingerprint": route.fingerprint,
        "provider": route.protocol,
        "protocol": route.protocol,
        "model_id": route.model_id,
        "instance_id": route.instance_id,
        "api_base": route.api_base,
        "is_local": route.is_local,
    })
}

/// Observe the local context of the model a chat selected, without changing its provider model.
/// Codex can use Responses endpoints, so this does not do Claude's CLI endpoint preparation.
pub async fn observe_selected(
    state: Option<&AiState>,
    machine: &str,
    selector: &str,
) -> Result<Option<(Value, Value)>, &'static str> {
    let Some((name, selected)) =
        parse_endpoint_model_selector(selector.trim()).map_err(|_| SELECTOR)?
    else {
        return Ok(None);
    };
    let state = state.ok_or(UNKNOWN)?;
    let config = state.config().ok_or(UNKNOWN)?;
    let endpoint = config.generation_endpoints().remove(&name).ok_or(UNKNOWN)?;
    let selected = named(selected.unwrap_or_else(|| endpoint.model.trim().to_owned()))?;
    // Codex owns model discovery. A route observation needs its resolved model name.
    if selected == AUTO {
        return Ok(None);
    }
    let address = Url::parse(endpoint.api_base.trim()).map_err(|_| ADDRESS)?;
    if !address.username().is_empty()
        || address.password().is_some()
        || address.query().is_some()
        || address.fragment().is_some()
        || !state.host().allows_generation(&config, &name)
    {
        return Err(ADDRESS);
    }
    let expected = identity(&config, &name, &endpoint);
    let key = config
        .generation_endpoint_key(&name, state.secrets())
        .await
        .map_err(|_| CREDENTIAL)?;
    let credential = key.as_deref().and_then(LocalContextCredential::from_key);
    let Some(route) = LocalContextRoute::from_endpoint(
        machine,
        &name,
        &endpoint,
        &selected,
        None,
        credential.as_ref(),
    )
    .filter(|route| route.is_local) else {
        return Ok(None);
    };
    let observed = if let Some(service) = state.local_context() {
        service.refresh(route.clone()).await;
        service.get_observation(&route).await
    } else {
        None
    };
    if current_identity(state, selector) != Some(expected) {
        return Err(ADDRESS);
    }
    Ok(Some((stored_route(&route), json!(observed))))
}

impl fmt::Debug for PreparedEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedEndpoint")
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

/// What a provider CLI needs to run on a generation endpoint: `resolve_spawn_generation_endpoint`
/// (mcp_proxy/tools/spawn_agent/_generation_endpoint.py).
#[derive(Clone, Default)]
pub struct LaunchEndpoint {
    /// The model the server knows, never a selector. It is `auto` only with a `lookup`.
    pub model: String,
    /// The address the provider's own variable gets. Codex gets none; it reads its overrides.
    pub api_base: Option<String>,
    pub api_token: Option<String>,
    /// They name the key's variable and never hold the key.
    pub codex_config_overrides: Vec<String>,
    /// The server's host, when the overrides alone name its address.
    pub sandbox_host: Option<String>,
    /// The key's variable for the child alone.
    pub child_env: BTreeMap<String, String>,
    /// Whether the server runs on the agent's machine.
    pub is_local: bool,
    pub route: Option<LocalContextRoute>,
    /// What the agent's machine asks its own server, when only that server can name the model.
    pub lookup: Option<ModelLookup>,
}

/// A model server on the agent's own machine that is to name its loaded model.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelLookup {
    pub protocol: String,
    pub api_base: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub api_key: Option<String>,
}

impl fmt::Debug for ModelLookup {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelLookup")
            .field("protocol", &self.protocol)
            .finish_non_exhaustive()
    }
}

/// The model that the server of `lookup` has loaded. This loads and unloads nothing. An error is
/// a fixed text that names no address, key or server answer.
pub async fn loaded_model(host: &dyn AiHost, lookup: &ModelLookup) -> Result<String, &'static str> {
    let server = Server {
        host,
        grant: None,
        base: vllm_origin(&lookup.api_base),
        auth: lookup.api_key.as_deref().map(bearer).transpose()?,
    };
    let wanted = AUTO.to_owned();
    named(match lookup.protocol.as_str() {
        "vllm" => server.vllm(wanted).await?,
        "lmstudio" => server.lm_studio(wanted, None).await?,
        "ollama" => server.ollama(wanted, None).await?,
        _ => return Err(GENERIC_AUTO),
    })
}

impl LaunchEndpoint {
    /// The route as Python stores it in a session variable, without the key.
    pub fn stored_route(&self) -> Option<Value> {
        self.route.as_ref().map(stored_route)
    }
}

impl fmt::Debug for LaunchEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LaunchEndpoint")
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

/// Prepare what `model` selects for a launch of `provider`. `None` when it is a plain model. An
/// error is a fixed text that names no address, key or provider answer. `busy` tells whether
/// agents still run on this machine's local models. It is asked only before a loaded model would
/// be unloaded. `elsewhere` tells that the agent runs on another machine. This stores nothing.
pub async fn prepare_launch(
    state: &AiState,
    provider: &str,
    model: &str,
    elsewhere: bool,
    busy: BoxFut<'_, bool>,
) -> Result<Option<LaunchEndpoint>, &'static str> {
    let codex = provider == "codex";
    let Some(ready) = ready(state, model, codex, elsewhere, Some(busy)).await? else {
        return Ok(None);
    };
    let Ready {
        name,
        endpoint,
        model,
        key,
        ..
    } = ready;
    let mut launch = LaunchEndpoint {
        is_local: ready.is_local,
        route: ready.route,
        lookup: ready.lookup,
        ..LaunchEndpoint::default()
    };
    if !codex {
        launch.api_base = Some(endpoint.api_base);
        launch.api_token = key;
    } else {
        let address = Url::parse(&endpoint.api_base).map_err(|_| ADDRESS)?;
        launch.sandbox_host = address
            .host_str()
            .map(|host| host.trim_matches(['[', ']']).to_owned());
        launch.codex_config_overrides = if endpoint.wire_api == "responses" {
            config_overrides(&ProbeEndpoint {
                name,
                protocol: endpoint.protocol,
                wire_api: endpoint.wire_api,
                api_base: endpoint.api_base,
                model: model.clone(),
                api_key: key.clone(),
                tool_chat: endpoint.tool_chat,
            })
        } else {
            // The machine that looks the model up adds its name.
            let found = launch.lookup.is_none().then_some(model.as_str());
            server_overrides(&name, &endpoint, found, key.is_some())
        };
        launch
            .child_env
            .extend(key.map(|key| (KEY_VARIABLE.to_owned(), key)));
    }
    launch.model = model;
    Ok(Some(launch))
}

/// `codex_endpoint_config_overrides` (ai/codex_endpoint.py) for a vLLM, LM Studio or Ollama server.
/// Codex's own entries for the last two know only the address on its own machine.
fn server_overrides(
    name: &str,
    endpoint: &GenerationEndpoint,
    model: Option<&str>,
    keyed: bool,
) -> Vec<String> {
    let quoted = |text: &str| json!(text).to_string();
    let protocol = endpoint.protocol.as_str();
    let title = match protocol {
        "lmstudio" => "LM Studio",
        "ollama" => "Ollama",
        _ => "vLLM",
    };
    let provider = format!("gobby-{protocol}-{name}");
    let setting = |name: &str, value: &str| {
        let value = quoted(value);
        format!("model_providers.{provider}.{name}={value}")
    };
    let mut overrides = vec![format!("model_provider={}", quoted(&provider))];
    overrides.extend(model.map(|model| format!("model={}", quoted(model))));
    overrides.extend([
        setting("name", &format!("{title} ({name})")),
        setting(
            "base_url",
            &format!("{}/v1", vllm_origin(&endpoint.api_base)),
        ),
    ]);
    if keyed {
        overrides.push(setting("env_key", KEY_VARIABLE));
    }
    overrides.push(setting("wire_api", "responses"));
    if keyed {
        overrides.push(format!(
            "shell_environment_policy.exclude={}",
            json!([KEY_VARIABLE])
        ));
    }
    overrides.push("features.shell_snapshot=false".to_owned());
    overrides
}

/// Prepare what `model` selects. `None` when it is a plain model. An error is a fixed text that
/// names no address, key or provider answer.
pub async fn prepare(
    state: &AiState,
    model: &str,
) -> Result<Option<PreparedEndpoint>, &'static str> {
    let ready = ready(state, model, false, false, None).await?;
    Ok(ready.map(|ready| PreparedEndpoint {
        model: ready.model,
        api_base: ready.endpoint.api_base,
        key: ready.key,
        route: ready.route,
        identity: ready.identity,
    }))
}

/// An endpoint that passed every check and whose model is available.
struct Ready {
    name: String,
    /// Its address is the checked form.
    endpoint: GenerationEndpoint,
    model: String,
    key: Option<String>,
    route: Option<LocalContextRoute>,
    is_local: bool,
    lookup: Option<ModelLookup>,
    identity: EndpointIdentity,
}

/// `codex` tells whether Codex itself talks to the endpoint, `elsewhere` whether another machine
/// does. Without `busy` a loaded model is replaced unasked.
async fn ready(
    state: &AiState,
    model: &str,
    codex: bool,
    elsewhere: bool,
    busy: Option<BoxFut<'_, bool>>,
) -> Result<Option<Ready>, &'static str> {
    // The caller passes a plain model on as it is.
    named(model.to_owned())?;
    let selector = model.trim();
    if selector == "local" || selector.starts_with("local:") {
        return Err(REMOVED);
    }
    let Some((name, selected)) = parse_endpoint_model_selector(selector).map_err(|_| SELECTOR)?
    else {
        return Ok(None);
    };
    // One snapshot, so that the address, the key and the identity belong together.
    let config = state.config().ok_or(UNKNOWN)?;
    let mut endpoint = config.generation_endpoints().remove(&name).ok_or(UNKNOWN)?;
    let requested = named(selected.unwrap_or_else(|| endpoint.model.trim().to_owned()))?;
    let responses = endpoint.wire_api == "responses";
    if responses && !codex {
        return Err(RESPONSES);
    }
    if codex && !responses && endpoint.protocol == "openai-compatible" {
        return Err(CODEX_PROTOCOL);
    }
    if endpoint.protocol == "openai-compatible" && requested == AUTO {
        return Err(GENERIC_AUTO);
    }
    let address = Url::parse(endpoint.api_base.trim()).map_err(|_| ADDRESS)?;
    let signed = !address.username().is_empty() || address.password().is_some();
    // Each of them can hold a key.
    let extended = address.query().is_some() || address.fragment().is_some();
    if signed || extended || !state.host().allows_generation(&config, &name) {
        return Err(ADDRESS);
    }
    let identity = identity(&config, &name, &endpoint);
    // From here on only the form that was checked, which is also the stored route's.
    endpoint.api_base = address.as_str().trim_end_matches('/').to_owned();
    let key = config
        .generation_endpoint_key(&name, state.secrets())
        .await
        .map_err(|_| CREDENTIAL)?
        .filter(|key| !key.is_empty());
    let auth = key.as_deref().map(bearer).transpose()?;
    if responses && key.is_none() {
        return Err(CREDENTIAL);
    }
    let is_local = address.host_str().is_some_and(is_loopback_host);
    let mut server = Server {
        host: state.host(),
        grant: Some((&config, &name)),
        base: vllm_origin(&endpoint.api_base),
        auth,
    };
    // There the address is another server than the one this machine reaches.
    let unseen = elsewhere && is_local;
    let model = match endpoint.protocol.as_str() {
        // Python asks a Responses endpoint nothing beforehand.
        _ if responses || unseen => requested,
        "vllm" => server.vllm(requested).await?,
        "lmstudio" => server.lm_studio(requested, busy).await?,
        "ollama" => {
            // Python sends no key to Ollama's own interface.
            server.auth = None;
            server.ollama(requested, busy).await?
        }
        _ => requested,
    };
    // With `auto` the server chose it.
    let model = named(model)?;
    let lookup = (unseen && !responses && model == AUTO).then(|| ModelLookup {
        protocol: endpoint.protocol.clone(),
        api_base: endpoint.api_base.clone(),
        api_key: key.clone().filter(|_| endpoint.protocol != "ollama"),
    });
    let credential = key.as_deref().and_then(LocalContextCredential::from_key);
    let route = state.local_store().and_then(|store| {
        let machine = &store.machine_id;
        LocalContextRoute::from_endpoint(
            machine,
            &name,
            &endpoint,
            &model,
            None,
            credential.as_ref(),
        )
    });
    Ok(Some(Ready {
        name,
        endpoint,
        model,
        key,
        route: route.filter(|route| route.is_local && !responses && !unseen),
        is_local,
        lookup,
        identity,
    }))
}

/// The identity that `prepare` would give the endpoint of `model` now. `None` when `model`
/// selects no endpoint, or one that was removed or is forbidden. It sends no request and opens
/// no key.
pub fn current_identity(state: &AiState, model: &str) -> Option<EndpointIdentity> {
    let (name, _) = parse_endpoint_model_selector(model.trim()).ok()??;
    let config = state.config()?;
    let endpoint = config.generation_endpoints().remove(&name)?;
    let allowed = state.host().allows_generation(&config, &name);
    allowed.then(|| identity(&config, &name, &endpoint))
}

fn identity(
    config: &AiConfigSnapshot,
    name: &str,
    endpoint: &GenerationEndpoint,
) -> EndpointIdentity {
    let GenerationEndpoint {
        api_base,
        protocol,
        wire_api,
        ..
    } = endpoint;
    let key = config.generation_endpoint_key_identity(name, &KEYS);
    EndpointIdentity(KEYS.hash_one((name, api_base, protocol, wire_api, key)))
}

/// The model's name, if a CLI cannot take it for an option.
pub fn named(model: String) -> Result<String, &'static str> {
    if model.starts_with('-') || model.contains(char::is_control) {
        return Err(MODEL_NAME);
    }
    Ok(model)
}

fn bearer(key: &str) -> Result<HeaderValue, &'static str> {
    let mut value = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| CREDENTIAL)?;
    value.set_sensitive(true);
    Ok(value)
}

/// The text a model server gives as a name, if there is one.
fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// The loaded instances of one LM Studio model.
fn instances(model: &Value) -> impl Iterator<Item = &str> {
    items(&model["loaded_instances"]).filter_map(|instance| text(&instance["id"]))
}

/// Every text that names one LM Studio model.
fn names(model: &Value) -> impl Iterator<Item = &str> {
    ["key", "display_name", "selected_variant"]
        .into_iter()
        .filter_map(|field| text(&model[field]))
        .chain(items(&model["variants"]).filter_map(text))
        .chain(instances(model))
}

/// Refuse to unload a model that running agents may use.
async fn may_unload(busy: Option<BoxFut<'_, bool>>) -> Result<(), &'static str> {
    if let Some(busy) = busy
        && busy.await
    {
        return Err(BUSY);
    }
    Ok(())
}

/// The request that makes Ollama keep a model for `seconds`: 0 unloads it, -1 keeps it loaded.
fn keep(model: &str, seconds: i32) -> Value {
    json!({"model": model, "messages": [], "keep_alive": seconds, "stream": false})
}

/// The model server behind one endpoint. A configuration change ends its next request.
struct Server<'a> {
    host: &'a dyn AiHost,
    /// The configured endpoint. A lookup on the agent's machine has none.
    grant: Option<(&'a AiConfigSnapshot, &'a str)>,
    base: String,
    auth: Option<HeaderValue>,
}

impl Server<'_> {
    /// The body of the answer, or `None` when its status is no success. `limit` holds for the
    /// whole exchange, so a slow answer cannot hold it open.
    async fn request(
        &self,
        path: &str,
        body: Option<Value>,
        limit: Duration,
    ) -> Result<Option<Bytes>, &'static str> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(auth) = &self.auth {
            headers.insert(AUTHORIZATION, auth.clone());
        }
        let request = HostRequest {
            method: if body.is_some() {
                Method::POST
            } else {
                Method::GET
            },
            url: format!("{}{path}", self.base),
            headers,
            body: body.map_or_else(Bytes::new, |body| body.to_string().into()),
            timeouts: HostTimeouts {
                connect: limit,
                read: limit,
            },
        };
        let has_key = self.auth.is_some();
        let sent = async {
            match self.grant {
                Some((config, name)) => {
                    let sent = self.host.send_generation(config, name, has_key, request);
                    sent.await.ok()
                }
                None => self.host.send(request).await.ok(),
            }
        };
        match timeout(limit, sent).await {
            Ok(Some(response)) => Ok(response.status.is_success().then_some(response.body)),
            _ => Err(UNREACHABLE),
        }
    }

    async fn catalogue(&self, path: &str, limit: Duration) -> Result<Value, &'static str> {
        let body = self.request(path, None, limit).await?.ok_or(REJECTED)?;
        serde_json::from_slice(&body)
            .ok()
            .filter(Value::is_object)
            .ok_or(CATALOGUE)
    }

    async fn load(&self, path: &str, body: Value) -> Result<(), &'static str> {
        let answer = self.request(path, Some(body), LOAD_LIMIT).await?;
        answer.map(|_| ()).ok_or(REJECTED)
    }

    /// As in Python, a refused unload is skipped. Without an answer the preparation ends.
    async fn unload(&self, path: &str, body: Value, limit: Duration) -> Result<(), &'static str> {
        if self.request(path, Some(body), limit).await?.is_none() {
            tracing::warn!("A model server refused to unload a model");
        }
        Ok(())
    }

    async fn vllm(&self, wanted: String) -> Result<String, &'static str> {
        let catalogue = self.catalogue("/v1/models", LIST_LIMIT).await?;
        let mut served = served_model_ids(&catalogue);
        if wanted == AUTO {
            return match served.pop() {
                Some(only) if served.is_empty() => Ok(only),
                _ => Err(NOT_ONE_SERVED),
            };
        }
        served.contains(&wanted).then_some(wanted).ok_or(NOT_SERVED)
    }

    async fn lm_studio(
        &self,
        wanted: String,
        busy: Option<BoxFut<'_, bool>>,
    ) -> Result<String, &'static str> {
        let catalogue = self
            .catalogue("/api/v1/models", LM_STUDIO_LIST_LIMIT)
            .await?;
        let models = catalogue["models"].as_array().ok_or(CATALOGUE)?;
        let loaded: Vec<&str> = models.iter().flat_map(instances).collect();
        if wanted == AUTO {
            let first = loaded.first().ok_or(NOTHING_LOADED)?;
            return Ok((*first).to_owned());
        }
        let found = models
            .iter()
            .find(|model| names(model).any(|name| name == wanted));
        if found.is_some_and(|model| instances(model).next().is_some()) {
            return Ok(wanted);
        }
        if !loaded.is_empty() {
            may_unload(busy).await?;
        }
        for instance in loaded {
            let body = json!({"instance_id": instance});
            self.unload("/api/v1/models/unload", body, LM_STUDIO_UNLOAD_LIMIT)
                .await?;
        }
        let key = found.and_then(|model| text(&model["key"]));
        let body = json!({"model": key.unwrap_or(&wanted)});
        self.load("/api/v1/models/load", body).await?;
        Ok(wanted)
    }

    async fn ollama(
        &self,
        wanted: String,
        busy: Option<BoxFut<'_, bool>>,
    ) -> Result<String, &'static str> {
        let running = self.catalogue("/api/ps", LIST_LIMIT).await?;
        let loaded: Vec<&str> = items(&running["models"])
            .filter_map(|model| text(&model["model"]).or_else(|| text(&model["name"])))
            .collect();
        if wanted == AUTO {
            let first = loaded.first().ok_or(NOTHING_LOADED)?;
            return Ok((*first).to_owned());
        }
        if loaded.contains(&wanted.as_str()) {
            return Ok(wanted);
        }
        if !loaded.is_empty() {
            may_unload(busy).await?;
        }
        for model in loaded {
            self.unload("/api/chat", keep(model, 0), LOAD_LIMIT).await?;
        }
        self.load("/api/chat", keep(&wanted, -1)).await?;
        Ok(wanted)
    }
}

#[cfg(test)]
#[path = "endpoint_prepare/tests.rs"]
mod tests;
