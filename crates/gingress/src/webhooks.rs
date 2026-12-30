//! HTTP routes for listing and testing configured webhooks.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{State, rejection::BytesRejection};
use axum::http::{Method, Response, StatusCode, Uri};
use axum::routing::{get, post};
use gobby_core::admission::{BrowserScope, ObjectScope};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::domain_error::{DomainError, DomainErrorClass, http};
use gobby_core::family::FamilyContext;
use gobby_core::route_family::RouteFamily;
use gobby_core::webhook_transport::{
    Resolution, Resolver, WebhookError, WebhookRequest, WebhookTransport,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::hook_responses;

const LIST_PATH: &str = "/api/webhooks";
const TEST_PATH: &str = "/api/webhooks/test";
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Native webhook routes backed by the front door's configuration snapshot.
pub struct WebhooksFamily<S> {
    context: fn(&S) -> &FamilyContext,
}

impl<S> WebhooksFamily<S> {
    /// Connect the routes to the front door's shared context.
    pub const fn new(context: fn(&S) -> &FamilyContext) -> Self {
        Self { context }
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for WebhooksFamily<S> {
    fn name(&self) -> &'static str {
        "webhooks"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[LIST_PATH]
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn router(&self) -> Router<S> {
        let context = self.context;
        Router::new()
            .route(
                LIST_PATH,
                get(move |State(state): State<S>| async move { list(context(&state)) }),
            )
            .route(
                TEST_PATH,
                post(move |State(state): State<S>, body| async move {
                    test(context(&state), body).await
                }),
            )
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&ListScope)
    }
}

struct ListScope;

impl BrowserScope for ListScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        (*method == Method::GET && path == LIST_PATH).then_some(ObjectScope::ProjectSelector)
    }
}

struct WebhooksConfig {
    enabled: bool,
    endpoints: Vec<Endpoint>,
}

#[derive(Deserialize)]
struct Endpoint {
    name: String,
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    events: Vec<String>,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    #[serde(default)]
    can_block: bool,
    #[serde(default)]
    fail_closed: bool,
    #[serde(default = "default_timeout")]
    timeout: f64,
    #[serde(default = "default_retry_count")]
    retry_count: u32,
}

fn enabled_by_default() -> bool {
    true
}

fn default_timeout() -> f64 {
    10.0
}

fn default_retry_count() -> u32 {
    3
}

fn config(context: &FamilyContext) -> Option<WebhooksConfig> {
    let epoch = context.config_epoch();
    if epoch.revision == 0 {
        return None;
    }
    let enabled = epoch
        .active_values
        .get("hook_extensions.webhooks.enabled")
        .map_or(Some(true), Value::as_bool)?;
    let endpoints = match epoch
        .active_values
        .get("hook_extensions.webhooks.endpoints")
    {
        Some(value) => Vec::deserialize(value).ok()?,
        None => Vec::new(),
    };
    Some(WebhooksConfig { enabled, endpoints })
}

fn list(context: &FamilyContext) -> Response<Body> {
    let Some(config) = config(context) else {
        return hook_responses::json(
            StatusCode::OK,
            &json!({"success": true, "enabled": false, "endpoints": []}),
        );
    };
    let endpoints: Vec<_> = config
        .endpoints
        .into_iter()
        .map(|endpoint| {
            json!({
                "name": endpoint.name,
                "url": visible_url(&endpoint.url),
                "events": endpoint.events,
                "enabled": endpoint.enabled,
                "can_block": endpoint.can_block,
                "fail_closed": endpoint.fail_closed,
                "timeout": endpoint.timeout,
                "retry_count": endpoint.retry_count,
            })
        })
        .collect();
    hook_responses::json(
        StatusCode::OK,
        &json!({"success": true, "enabled": config.enabled, "endpoints": endpoints}),
    )
}

fn visible_url(raw: &str) -> Option<String> {
    let uri: Uri = raw.parse().ok()?;
    let scheme = uri.scheme_str()?;
    let host = uri.host().filter(|host| !host.is_empty())?;
    Some(match uri.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

fn bad_request(detail: &str) -> Response<Body> {
    let (status, body) = http::parts(&DomainError::new(DomainErrorClass::Validation, detail));
    hook_responses::json(status, &body)
}

fn failure(error: impl Into<String>) -> Response<Body> {
    hook_responses::json(
        StatusCode::OK,
        &json!({"success": false, "error": error.into()}),
    )
}

fn name_is_empty(name: &Value) -> bool {
    match name {
        Value::Null => true,
        Value::Bool(value) => !value,
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
    }
}

async fn test(context: &FamilyContext, body: Result<Bytes, BytesRejection>) -> Response<Body> {
    let Some(body) = body
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    else {
        return bad_request("Invalid JSON body");
    };
    let Some(body) = body.as_object() else {
        return failure("Webhook test failed");
    };
    let name = body.get("name").unwrap_or(&Value::Null);
    if name_is_empty(name) {
        return bad_request("Webhook name required");
    }
    let Some(config) = config(context) else {
        return failure("Configuration not available");
    };
    if !config.enabled {
        return failure("Webhooks are disabled");
    }
    let Some(endpoint) = config
        .endpoints
        .iter()
        .find(|endpoint| Some(endpoint.name.as_str()) == name.as_str())
    else {
        let name = name
            .as_str()
            .map_or_else(|| name.to_string(), str::to_owned);
        return failure(format!("Webhook not found: {name}"));
    };
    if !endpoint.enabled {
        return failure(format!("Webhook is disabled: {}", endpoint.name));
    }

    let Ok(elapsed) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return failure("Webhook test failed");
    };
    let default_event = Value::from("notification");
    let payload = json!({
        "event_type": body.get("event_type").unwrap_or(&default_event),
        "test": true,
        "timestamp": elapsed.as_secs_f64(),
        "data": {
            "message": format!("Test event from gobby CLI for webhook '{}'", endpoint.name),
        },
    });
    send(endpoint, &payload, &DnsResolver).await
}

struct DnsResolver;

impl Resolver for DnsResolver {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> Resolution<'a> {
        Box::pin(async move { Ok(tokio::net::lookup_host((host, port)).await?.collect()) })
    }
}

// The transport reports a rejected URL and failed DNS using the same error.
// Remember whether it reached DNS without retaining the host or error text.
struct LookupTracker<'a> {
    resolver: &'a dyn Resolver,
    started: AtomicBool,
}

impl Resolver for LookupTracker<'_> {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> Resolution<'a> {
        self.started.store(true, Ordering::Relaxed);
        self.resolver.resolve(host, port)
    }
}

async fn send(endpoint: &Endpoint, payload: &Value, resolver: &dyn Resolver) -> Response<Body> {
    let Ok(timeout) = Duration::try_from_secs_f64(endpoint.timeout) else {
        return failure("Webhook test failed");
    };
    let mut headers: Vec<_> = endpoint
        .headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        headers.push(("content-type", "application/json"));
    }

    let body = payload.to_string();
    let resolver = LookupTracker {
        resolver,
        started: AtomicBool::new(false),
    };
    let started = Instant::now();
    let result = WebhookTransport {
        resolver: &resolver,
    }
    .execute(WebhookRequest {
        url: &endpoint.url,
        method: "POST",
        headers: &headers,
        body: Some(body.as_bytes()),
        // The destination comes from operator configuration. Local receivers are supported.
        allow_private_addresses: true,
        max_response_bytes: MAX_RESPONSE_BYTES,
        max_attempts: 1,
        attempt_timeout: timeout,
        total_timeout: timeout,
        retry_delay: Duration::ZERO,
    })
    .await;

    match result {
        Ok(response) => {
            let status = response.status;
            let success = (200..300).contains(&status);
            hook_responses::json(
                StatusCode::OK,
                &json!({
                    "success": success,
                    "status_code": status,
                    "response_time_ms": started.elapsed().as_secs_f64() * 1000.0,
                    "error": (!success).then(|| format!("HTTP {status}")),
                }),
            )
        }
        Err(WebhookError::Timeout) => failure("Request timed out"),
        Err(WebhookError::InvalidRequest) if resolver.started.load(Ordering::Relaxed) => {
            failure("Request failed")
        }
        Err(
            WebhookError::DeliveryFailed
            | WebhookError::HeaderRefused
            | WebhookError::ResponseTooLarge,
        ) => failure("Request failed"),
        Err(_) => failure("Webhook test failed"),
    }
}

#[cfg(test)]
#[path = "webhooks/tests.rs"]
mod tests;
