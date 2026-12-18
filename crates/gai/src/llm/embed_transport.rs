//! The embedding provider transport: key resolution, provider selection (Python's
//! `_resolve_embedding_provider`), and the OpenAI SDK's redirect and retry layers
//! (openai 2.15.0 over httpx 0.28.1). Key material never leaves this module.

use std::fmt;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use bytes::Bytes;
use serde_json::json;

use tokio::time::Instant;

use crate::AiState;
use crate::config::{AiConfigSnapshot, EmbeddingBinding};
use crate::host::{HostRequest, HostResponse, HostTimeouts, TransportError};
use crate::registry::display_api_base;

const OPENAI_CLOUD_API_BASE: &str = "https://api.openai.com/v1";
/// Python's `_OPENAI_CLOUD_MODEL_DIMS` keys.
const OPENAI_CLOUD_MODELS: [&str; 3] = [
    "text-embedding-3-small",
    "text-embedding-3-large",
    "text-embedding-ada-002",
];
/// Python's `api_key or "unused"` for an endpoint with an API base.
const PLACEHOLDER_KEY: &str = "unused";
/// openai `DEFAULT_MAX_RETRIES`, `INITIAL_RETRY_DELAY` and `MAX_RETRY_DELAY`.
const SDK_MAX_RETRIES: u32 = 2;
const SDK_INITIAL_DELAY: f64 = 0.5;
const SDK_MAX_DELAY: f64 = 8.0;
/// httpx `DEFAULT_MAX_REDIRECTS`.
const MAX_REDIRECTS: usize = 20;
/// openai `DEFAULT_TIMEOUT`: 5 s to connect, 600 s per read.
const TIMEOUTS: HostTimeouts = HostTimeouts {
    connect: Duration::from_secs(5),
    read: Duration::from_secs(600),
};
/// `_LM_STUDIO_READINESS_TIMEOUT`, `_INITIAL_DELAY` and `_MAX_DELAY`, and the probe's 5 s.
const READINESS_TIMEOUT: Duration = Duration::from_secs(20);
const READINESS_INITIAL_DELAY: Duration = Duration::from_millis(250);
const READINESS_MAX_DELAY: Duration = Duration::from_secs(2);
const PROBE_TIMEOUTS: HostTimeouts = HostTimeouts {
    connect: Duration::from_secs(5),
    read: Duration::from_secs(5),
};

/// The selected endpoint, for cache keys. Its value is the raw API base, so it prints
/// nothing.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct EndpointId(String);

impl fmt::Debug for EndpointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EndpointId([redacted])")
    }
}

/// One request's resolved provider. Only the accessors leave this module.
pub(crate) struct PreparedEmbedding {
    model: String,
    native_model: String,
    dim: u32,
    query_prefix: Option<String>,
    display_base: String,
    endpoint: EndpointId,
    url: String,
    authorization: HeaderValue,
    key: Option<String>,
}

impl PreparedEmbedding {
    /// The model as requested or configured, which Python prints and returns.
    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    pub(crate) fn dim(&self) -> u32 {
        self.dim
    }

    pub(crate) fn query_prefix(&self) -> Option<&str> {
        self.query_prefix.as_deref()
    }

    /// `api_base=` text of the S4 messages: scheme, host, port and path, `[invalid]` for
    /// a value that does not parse, and Python's `None` for the OpenAI cloud.
    pub(crate) fn display_base(&self) -> &str {
        &self.display_base
    }

    pub(crate) fn endpoint_id(&self) -> &EndpointId {
        &self.endpoint
    }
}

impl fmt::Debug for PreparedEmbedding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedEmbedding")
            .field("model", &self.model)
            .field("native_model", &self.native_model)
            .field("dim", &self.dim)
            .field("display_base", &self.display_base)
            .finish_non_exhaustive()
    }
}

/// A request that produced no provider response. None carries provider or transport text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TransportFailure {
    /// S4 rows 7 and 8: the fixed provider-unavailable text. Nothing was sent.
    Unconfigured(String),
    /// The key binding could not be resolved. Nothing was sent; the reply is the generic
    /// 500.
    Unresolved,
    /// The SDK's `Connection error.`, after its retries.
    Connection,
    /// The SDK's `Request timed out.`, after its retries.
    Timeout,
}

pub(crate) async fn prepare_embeddings(
    state: &AiState,
    config: &AiConfigSnapshot,
    requested_model: Option<&str>,
) -> Result<PreparedEmbedding, TransportFailure> {
    let binding = config
        .embedding_binding(state.secrets())
        .await
        .map_err(|_| TransportFailure::Unresolved)?;
    PreparedEmbedding::new(&binding, requested_model)
}

impl PreparedEmbedding {
    /// Selects the provider for a resolved binding. No secret is read here, so the readiness
    /// health check builds its request from the binding it was given.
    pub(crate) fn new(
        binding: &EmbeddingBinding,
        requested_model: Option<&str>,
    ) -> Result<Self, TransportFailure> {
        select(binding, requested_model)
    }

    /// The configured or selected endpoint, for Python's local-endpoint checks.
    pub(crate) fn base(&self) -> &str {
        &self.endpoint.0
    }

    /// The model the provider receives, which recovery loads and pulls.
    pub(crate) fn native_model(&self) -> &str {
        &self.native_model
    }

    /// Preserve the selected model and key so recovery can perform normal model resolution.
    pub(crate) fn recovery_binding(&self) -> EmbeddingBinding {
        EmbeddingBinding {
            model: self.model.clone(),
            api_base: Some(self.endpoint.0.clone()),
            api_key: self.key.clone(),
            dim: self.dim,
            query_prefix: None,
        }
    }
}

fn select(
    binding: &EmbeddingBinding,
    requested_model: Option<&str>,
) -> Result<PreparedEmbedding, TransportFailure> {
    let model = requested_model
        .filter(|model| !model.is_empty())
        .unwrap_or(&binding.model)
        .to_owned();
    let key = binding.api_key.as_deref().filter(|key| !key.is_empty());
    let base = binding
        .api_base
        .as_deref()
        .map(str::trim)
        .filter(|base| !base.is_empty());
    let (native_model, selected, display_base) = match base {
        Some(base) => (
            strip_local_prefix(&model).to_owned(),
            base.to_owned(),
            display_api_base(base),
        ),
        None if !is_openai_cloud_model(&model) => {
            return Err(unavailable(
                &model,
                key,
                "local or OpenAI-compatible embedding models require an embedding API base",
            ));
        }
        None if key.is_none() => {
            return Err(unavailable(
                &model,
                key,
                "OpenAI cloud embeddings require an embedding API key",
            ));
        }
        None => (
            strip_openai_prefix(&model).to_owned(),
            OPENAI_CLOUD_API_BASE.to_owned(),
            "None".to_owned(),
        ),
    };
    let mut authorization =
        HeaderValue::from_str(&format!("Bearer {}", key.unwrap_or(PLACEHOLDER_KEY)))
            .map_err(|_| TransportFailure::Unresolved)?;
    authorization.set_sensitive(true);
    Ok(PreparedEmbedding {
        url: embeddings_url(&selected),
        endpoint: EndpointId(selected),
        model,
        native_model,
        dim: binding.dim,
        query_prefix: binding.query_prefix.clone(),
        display_base,
        authorization,
        key: key.map(str::to_owned),
    })
}

/// Python's `_wait_for_embedding_models_ready`: poll `GET {base}/models` until it answers
/// 2xx, for at most 20 s, following no redirect (a bare `httpx.AsyncClient`). The key goes
/// only to the configured base, and no Authorization is sent without one.
pub(crate) async fn models_ready(state: &AiState, base: &str, key: Option<&str>) -> bool {
    let mut headers = HeaderMap::new();
    if let Some(key) = key.filter(|key| !key.is_empty()) {
        let Ok(mut value) = HeaderValue::from_str(&format!("Bearer {key}")) else {
            return false;
        };
        value.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, value);
    }
    let url = endpoint_url(base, "models");
    let deadline = Instant::now() + READINESS_TIMEOUT;
    let mut delay = READINESS_INITIAL_DELAY;
    loop {
        let response = state
            .host()
            .send(HostRequest {
                method: Method::GET,
                url: url.clone(),
                headers: headers.clone(),
                body: Bytes::new(),
                timeouts: PROBE_TIMEOUTS,
            })
            .await;
        if response.is_ok_and(|response| response.status.is_success()) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(READINESS_MAX_DELAY);
    }
}

/// One SDK `embeddings.create` call: the request with its retries and redirects. A
/// provider error status comes back as a response, as the SDK raises it after retrying.
pub(crate) async fn post_embeddings(
    state: &AiState,
    prepared: &PreparedEmbedding,
    input: &[String],
) -> Result<HostResponse, TransportFailure> {
    let body = Bytes::from(
        json!({
            "input": input,
            "model": prepared.native_model,
            "encoding_format": "base64",
        })
        .to_string(),
    );
    let mut retries = 0;
    loop {
        let outcome = follow_redirects(state, prepared, body.clone()).await;
        let retry_after = match &outcome {
            Ok(response) if !should_retry(response) => return outcome,
            Ok(response) => retry_after(&response.headers),
            Err(_) => None,
        };
        if retries == SDK_MAX_RETRIES {
            return outcome;
        }
        let delay = retry_after.unwrap_or_else(|| {
            (SDK_INITIAL_DELAY * 2f64.powi(retries as i32)).min(SDK_MAX_DELAY)
                * state.host().jitter(0.75, 1.0)
        });
        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
        retries += 1;
    }
}

async fn follow_redirects(
    state: &AiState,
    prepared: &PreparedEmbedding,
    mut body: Bytes,
) -> Result<HostResponse, TransportFailure> {
    let mut method = Method::POST;
    let mut url = prepared.url.clone();
    let mut authorization = Some(prepared.authorization.clone());
    let mut redirects = 0;
    loop {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        if let Some(authorization) = &authorization {
            headers.insert(header::AUTHORIZATION, authorization.clone());
        }
        let response = state
            .host()
            .send(HostRequest {
                method: method.clone(),
                url: url.clone(),
                headers,
                body: body.clone(),
                timeouts: TIMEOUTS,
            })
            .await
            .map_err(|error| match error {
                TransportError::Timeout => TransportFailure::Timeout,
                TransportError::Connect(_) | TransportError::Other(_) => {
                    TransportFailure::Connection
                }
            })?;
        let Some(location) = redirect_location(&response) else {
            return Ok(response);
        };
        // httpx's TooManyRedirects and an unusable Location are transport errors.
        if redirects == MAX_REDIRECTS {
            return Err(TransportFailure::Connection);
        }
        redirects += 1;
        let next = join(&url, location).ok_or(TransportFailure::Connection)?;
        let next_method = redirect_method(&method, response.status);
        if next_method != method && next_method == Method::GET {
            body = Bytes::new();
        }
        if origin(&url) != origin(&next) && !is_https_upgrade(&url, &next) {
            authorization = None;
        }
        method = next_method;
        url = next;
    }
}

fn unavailable(model: &str, key: Option<&str>, reason: &str) -> TransportFailure {
    let key = if key.is_some() { "[set]" } else { "[not set]" };
    TransportFailure::Unconfigured(format!(
        "Embedding provider unavailable: {reason} (model={model}, api_base=None, api_key={key})"
    ))
}

fn strip_openai_prefix(model: &str) -> &str {
    match model.split_once('/') {
        Some((prefix, rest)) if prefix.eq_ignore_ascii_case("openai") => rest,
        _ => model,
    }
}

/// Resolve a configured local embedding alias to the provider's model ID.
pub fn strip_local_prefix(model: &str) -> &str {
    ["local:lm-studio/", "local:ollama/"]
        .iter()
        .find_map(|prefix| model.strip_prefix(prefix))
        .unwrap_or(model)
}

fn is_openai_cloud_model(model: &str) -> bool {
    OPENAI_CLOUD_MODELS.contains(&strip_openai_prefix(model))
}

/// `{base}/embeddings`, with the fragment dropped and any query kept after the path.
fn embeddings_url(base: &str) -> String {
    endpoint_url(base, "embeddings")
}

fn endpoint_url(base: &str, leaf: &str) -> String {
    let base = base.split_once('#').map_or(base, |(base, _)| base);
    let (path, query) = base
        .split_once('?')
        .map_or((base, None), |(path, query)| (path, Some(query)));
    let mut url = format!("{}/{leaf}", path.trim_end_matches('/'));
    if let Some(query) = query {
        url.push('?');
        url.push_str(query);
    }
    url
}

/// openai `_should_retry`.
fn should_retry(response: &HostResponse) -> bool {
    match response
        .headers
        .get("x-should-retry")
        .and_then(|value| value.to_str().ok())
    {
        Some("true") => return true,
        Some("false") => return false,
        _ => {}
    }
    let status = response.status;
    matches!(status.as_u16(), 408 | 409 | 429) || status.is_server_error()
}

/// openai `_parse_retry_after_header`, honored when it lies in (0, 60] seconds. The
/// HTTP-date form is not read, so it falls back to the backoff.
fn retry_after(headers: &HeaderMap) -> Option<f64> {
    let number = |name: &str| headers.get(name)?.to_str().ok()?.trim().parse::<f64>().ok();
    number("retry-after-ms")
        .map(|millis| millis / 1000.0)
        .or_else(|| number("retry-after"))
        .filter(|seconds| *seconds > 0.0 && *seconds <= 60.0)
}

/// httpx `has_redirect_location`.
fn redirect_location(response: &HostResponse) -> Option<&str> {
    matches!(response.status.as_u16(), 301 | 302 | 303 | 307 | 308)
        .then(|| response.headers.get(header::LOCATION)?.to_str().ok())
        .flatten()
}

/// httpx `_redirect_method`.
fn redirect_method(method: &Method, status: StatusCode) -> Method {
    match status {
        StatusCode::SEE_OTHER | StatusCode::FOUND if method != Method::HEAD => Method::GET,
        StatusCode::MOVED_PERMANENTLY if method == Method::POST => Method::GET,
        _ => method.clone(),
    }
}

/// Scheme, lowercase host and effective port.
fn origin(url: &str) -> Option<(String, String, u16)> {
    let uri = url.parse::<Uri>().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let port = uri.port_u16().or(match scheme.as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    })?;
    Some((scheme, uri.host()?.to_ascii_lowercase(), port))
}

/// httpx `is_https_redirect`: the same host moving from http on port 80 to https on 443.
fn is_https_upgrade(from: &str, to: &str) -> bool {
    match (origin(from), origin(to)) {
        (Some((from_scheme, from_host, 80)), Some((to_scheme, to_host, 443))) => {
            from_scheme == "http" && to_scheme == "https" && from_host == to_host
        }
        _ => false,
    }
}

/// The redirect target of `location` against `base`, as an absolute URL.
fn join(base: &str, location: &str) -> Option<String> {
    let location = location.trim();
    if location.parse::<Uri>().ok()?.scheme().is_some() {
        return Some(location.to_owned());
    }
    let uri = base.parse::<Uri>().ok()?;
    let scheme = uri.scheme_str()?;
    if let Some(authority_path) = location.strip_prefix("//") {
        return Some(format!("{scheme}://{authority_path}"));
    }
    let authority = uri.authority()?.as_str();
    let authority = authority.rsplit('@').next()?;
    if location.starts_with('/') {
        return Some(format!("{scheme}://{authority}{location}"));
    }
    let path = uri.path();
    if location.starts_with('?') {
        return Some(format!("{scheme}://{authority}{path}{location}"));
    }
    let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
    Some(format!("{scheme}://{authority}{directory}/{location}"))
}

#[cfg(test)]
#[path = "embed_transport/tests.rs"]
mod tests;
