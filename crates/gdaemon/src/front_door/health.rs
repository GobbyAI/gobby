//! Typed backend unavailability and the native `health` route family.

use std::error::Error;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, Response, StatusCode};
use axum::routing::get;
use gobby_core::admission::{BrowserScope, ObjectScope};
use gobby_core::route_family::RouteFamily;
use serde_json::json;

use super::FrontDoorState;
use super::proxy;

#[cfg(all(test, any(unix, windows)))]
mod port_tests;

/// Response header naming the gdaemon handler that answered a native route.
pub const SERVED_BY_HEADER: &str = "x-gobby-served-by";

/// What the front door knows about the Python backend when it refuses connections.
/// `Starting` needs the 5.2 supervisor; until then the backend is always `Down`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendState {
    Down,
    Starting,
}

impl BackendState {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendState::Down => "down",
            BackendState::Starting => "starting",
        }
    }
}

/// The typed 503 returned while the backend at `target` refuses connections.
pub fn unavailable(target: impl std::fmt::Display, state: BackendState) -> Response<Body> {
    unavailable_waiting(target, state, None)
}

/// The typed 503 for a backend in `state`, naming the supervisor's current wait reason when it
/// has one.
pub fn unavailable_waiting(
    target: impl std::fmt::Display,
    state: BackendState,
    wait: Option<&str>,
) -> Response<Body> {
    unavailable_with_admission(target, state, wait, None)
}

pub(crate) fn unavailable_with_admission(
    target: impl std::fmt::Display,
    state: BackendState,
    wait: Option<&str>,
    admission: Option<super::worker_admission::Admission>,
) -> Response<Body> {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        unavailable_body(target, state, wait, admission),
        true,
    )
}

pub(crate) fn unavailable_body(
    target: impl std::fmt::Display,
    state: BackendState,
    wait: Option<&str>,
    admission: Option<super::worker_admission::Admission>,
) -> serde_json::Value {
    let mut backend = json!({"state": state.as_str(), "target": target.to_string()});
    if let Some(wait) = wait {
        backend["wait"] = json!(wait);
    }
    if let Some(admission) = admission {
        backend["admission"] = admission.report();
    }
    json!({"status": "unavailable", "backend": backend})
}

/// The 502 returned when the backend accepted the connection but answered malformed.
/// `error` carries its whole source chain, so a hyper send failure names its cause.
pub fn bad_gateway(target: impl std::fmt::Display, error: impl Error) -> Response<Body> {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    let body = json!({
        "status": "bad_gateway",
        "backend": {"target": target.to_string()},
        "error": message,
    });
    json_response(StatusCode::BAD_GATEWAY, body, false)
}

/// Python's 404 for a request no route claims, which the no-worker form answers where the
/// worker form would proxy. The log omits query strings and pipeline decision tokens.
pub fn not_found<B>(request: &axum::http::Request<B>) -> Response<Body> {
    let decoded = super::request_path::of(request);
    let path = if decoded.starts_with("/api/pipelines/approve/") {
        "/api/pipelines/approve/<redacted>"
    } else if decoded.starts_with("/api/pipelines/reject/") {
        "/api/pipelines/reject/<redacted>"
    } else {
        request.uri().path()
    };
    tracing::info!(
        target: "gobby.daemon",
        method = %request.method(),
        path = %path,
        "no route claims this request"
    );
    json_response(StatusCode::NOT_FOUND, json!({"detail": "Not Found"}), false)
}

pub(crate) fn json_response(
    status: StatusCode,
    body: serde_json::Value,
    retry: bool,
) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if retry {
        headers.insert(RETRY_AFTER, HeaderValue::from_static("1"));
    }
    response
}

/// `/api/health` uses the proxy by default. Native mode answers from local observations.
pub struct HealthFamily;

impl RouteFamily<FrontDoorState> for HealthFamily {
    fn name(&self) -> &'static str {
        "health"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/health"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new().route("/api/health", get(native_health))
    }

    /// Only `/api/health` itself; every deeper path under the prefix is Python's, so a
    /// refused admission there is Python's to answer too.
    fn claims(&self, parts: &Parts) -> bool {
        parts.uri.path() == "/api/health"
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&HealthScope)
    }
}

/// Python serves `/api/health` to a caller a class B cookie confines, on GET only: its
/// FastAPI route adds no HEAD. The answer names no project, so the selector checks are its
/// scope.
struct HealthScope;

impl BrowserScope for HealthScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        (path == "/api/health" && method == Method::GET).then_some(ObjectScope::ProjectSelector)
    }
}

async fn native_health(State(state): State<FrontDoorState>, request: Request) -> Response<Body> {
    let mut response = if request.method() == Method::GET
        && let Some(response) = native_body(&state)
    {
        response
    } else {
        proxy::forward(&state, request).await
    };
    response
        .headers_mut()
        .insert(SERVED_BY_HEADER, HeaderValue::from_static("gdaemon"));
    response
}

/// The public terminal host fields Python's health route exposes.
#[derive(serde::Serialize)]
pub struct GtermHostHealth {
    pub enabled: bool,
    pub running: bool,
    pub adopted: bool,
    pub host_epoch: Option<String>,
    pub protocol_version: Option<u32>,
    pub frame_protocol_version: Option<u32>,
    pub capabilities: Vec<String>,
    pub restart_count: u64,
    pub backoff_seconds: f64,
    pub live_terminals: usize,
    pub orphaned_terminals: usize,
    pub last_error: Option<String>,
    pub host_mismatch: Option<String>,
    pub failure_reason: Option<String>,
}

/// An optional in-process snapshot provider. A missing provider omits `gterm_host`.
pub struct GtermHealthPort(pub Box<dyn Fn() -> Option<GtermHostHealth> + Send + Sync>);

#[cfg(any(unix, windows))]
fn native_body(state: &FrontDoorState) -> Option<Response<Body>> {
    use gobby_core::{bootstrap::RunMode, family::BackendStatus};

    // A detached front door has no daemon facts to compose. Keep its proxy behavior.
    let runtime = state.runtime.as_ref()?;
    let has_worker = state.client.forwards();
    let backend_unavailable = match *runtime.backend.borrow() {
        BackendStatus::Starting { .. } => false,
        BackendStatus::Refused { .. } => true,
        _ => has_worker,
    };
    if backend_unavailable || runtime.standby() {
        return Some(state.backend_unavailable());
    }

    let mode = match runtime.mode {
        RunMode::Standalone => "standalone",
        RunMode::Hub => "hub",
        RunMode::Node => "node",
    };
    let startup = state
        .context
        .extension::<crate::startup::progress::StartupProgress>()
        .map(|progress| progress.health_snapshot())
        .unwrap_or_default();
    let services = state.context.degraded().names();
    let hook = gobby_obs::hook_runtime::read(state.context.home());
    let status = if hook.is_degraded() || !services.is_empty() {
        "degraded"
    } else {
        "ok"
    };
    let mut payload = json!({
        "status": status,
        "mode": mode,
        "degraded_services": services,
        "hook_runtime": hook.to_json(),
        "install_dir": startup.install_dir,
        "restart_recovery_pending": !(startup.recovery_ready || (!has_worker && startup.done)),
    });
    if let Some(terminal) = state.context.extension::<GtermHealthPort>()
        && let Some(snapshot) = (terminal.0)()
    {
        payload["gterm_host"] = json!(snapshot);
    }
    Some(json_response(StatusCode::OK, payload, false))
}

#[cfg(not(any(unix, windows)))]
fn native_body(_: &FrontDoorState) -> Option<Response<Body>> {
    None
}

/// Adds native diagnostics to the public health response after any Compare diff.
pub(super) async fn with_admission_report(
    response: Response<Body>,
    admission: &super::worker_admission::AdmissionHandle,
    degraded: &gobby_core::family::DegradedServices,
) -> Response<Body> {
    let (mut parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, 1024 * 1024).await {
        Ok(bytes) => bytes,
        Err(error) => return bad_gateway("worker health", error),
    };
    let Ok(serde_json::Value::Object(mut payload)) = serde_json::from_slice(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let sealed_report = payload
        .get("backend")
        .and_then(|backend| backend.get("admission"))
        .cloned()
        .unwrap_or_else(|| admission.snapshot().report());
    payload.insert(
        "gdaemon".to_owned(),
        json!({"admission": sealed_report, "degraded": degraded.names()}),
    );
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    parts.headers.remove(axum::http::header::ETAG);
    Response::from_parts(
        parts,
        Body::from(serde_json::Value::Object(payload).to_string()),
    )
}

#[cfg(test)]
mod tests {
    use std::fmt;
    use std::net::SocketAddr;

    use http_body_util::BodyExt;

    use super::*;

    #[derive(Debug)]
    struct Wrapped(std::io::Error);

    impl fmt::Display for Wrapped {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("client error (SendRequest)")
        }
    }

    impl Error for Wrapped {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.0)
        }
    }

    #[tokio::test]
    async fn unavailable_names_the_supervisor_wait_reason() {
        let target = SocketAddr::from(([127, 0, 0, 1], 60987));
        let wait = "backend supervisor waiting on the lease lock held by admin lease request";
        let response = unavailable_waiting(target, BackendState::Starting, Some(wait));

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).expect("json body");
        assert_eq!(
            body,
            json!({
                "status": "unavailable",
                "backend": {"state": "starting", "target": "127.0.0.1:60987", "wait": wait},
            })
        );
    }

    #[tokio::test]
    async fn bad_gateway_error_names_its_source_chain() {
        let cause = std::io::Error::other("connection closed before message completed");
        let target = SocketAddr::from(([127, 0, 0, 1], 60987));
        let response = bad_gateway(target, Wrapped(cause));

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).expect("json body");
        assert_eq!(
            body,
            json!({
                "status": "bad_gateway",
                "backend": {"target": "127.0.0.1:60987"},
                "error": "client error (SendRequest): connection closed before message completed",
            })
        );
    }
}
