//! The native observability reads: `/api/admin/config`, `/api/admin/stats`,
//! `/api/admin/tokens/timeseries`, `/api/admin/usage`, `/api/admin/usage/ledger`, `/api/metrics/current`,
//! `/api/metrics/snapshots`, `/api/traces`, `/api/traces/{trace_id}`,
//! `/api/observations/unmodeled` and `/api/admin/status`.
//!
//! Project-confined callers see their own rows and rows without a project. Metric reads
//! return process-wide data for every admitted caller. Unmodeled observations carry no
//! project, so a confined caller is refused there (coordinator ruling 3a6863d1), where
//! Python serves every row. The status reports the whole daemon, so a confined caller is
//! refused there too (ruling 3067013c), where Python serves it.

mod ledger;
mod metrics;
mod observations;
mod prometheus;
mod query;
mod stats;
pub(crate) use stats::TASK_STATE;
mod status_route;
mod tokens;
mod traces;

pub use metrics::collect_current_metrics;

use std::sync::Arc;

use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, Request, Response, StatusCode};
use gobby_core::admission::{self, Admission, BrowserScope, Caller, ObjectScope, Refusal};
use gobby_core::bootstrap::DaemonPort;
use gobby_core::domain_error::http::python;
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim};
use serde_json::{Value, json};
use uuid::Uuid;

const CONFIG: &str = "/api/admin/config";
const STATS: &str = "/api/admin/stats";
const TIMESERIES: &str = "/api/admin/tokens/timeseries";
const USAGE: &str = "/api/admin/usage";
const LEDGER: &str = "/api/admin/usage/ledger";
const CURRENT: &str = "/api/metrics/current";
const PROMETHEUS: &str = "/api/admin/metrics";
const SNAPSHOTS: &str = "/api/metrics/snapshots";
const TRACES: &str = "/api/traces";
const TRACE: &str = "/api/traces/{}";
const UNMODELED: &str = "/api/observations/unmodeled";
const STATUS: &str = "/api/admin/status";

const fn get(path: PathMatch) -> RouteClaim {
    RouteClaim {
        method: Some(Method::GET),
        path,
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

/// The reads OBS answers natively; every other OBS path stays with Python.
pub(crate) const CLAIMS: &[RouteClaim] = &[
    get(PathMatch::Exact(CONFIG)),
    get(PathMatch::Exact(STATS)),
    get(PathMatch::Exact(TIMESERIES)),
    get(PathMatch::Exact(USAGE)),
    get(PathMatch::Exact(LEDGER)),
    get(PathMatch::Exact(CURRENT)),
    get(PathMatch::Exact(PROMETHEUS)),
    get(PathMatch::Exact(SNAPSHOTS)),
    get(PathMatch::Exact(TRACES)),
    get(PathMatch::Template(TRACE)),
    get(PathMatch::Exact(UNMODELED)),
    get(PathMatch::Exact(STATUS)),
];

/// The trace id of a `/api/traces/{trace_id}` path: one non-empty segment.
fn trace_id(path: &str) -> Option<&str> {
    path.strip_prefix("/api/traces/")
        .filter(|id| !id.is_empty() && !id.contains('/'))
}

/// A confined browser's claimed reads are scoped by the project selectors the request
/// carries, except the unmodeled observations and the daemon status, which no project
/// scopes and which it is refused.
pub(crate) struct AdminScope;

impl BrowserScope for AdminScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        if !CLAIMS
            .iter()
            .any(|claim| claim.matches(method, path, false))
        {
            return None;
        }
        Some(if matches!(path, UNMODELED | STATUS | PROMETHEUS) {
            ObjectScope::Refuse
        } else {
            ObjectScope::ProjectSelector
        })
    }
}

/// What the start hook takes from the process context.
pub(crate) struct AdminState {
    ctx: FamilyContext,
    pool: Option<Arc<Pool>>,
    port: Option<u16>,
    /// When the family started, which `uptime_seconds` counts from.
    started: std::time::Instant,
}

impl AdminState {
    pub(crate) fn from_context(ctx: &FamilyContext) -> Self {
        Self {
            ctx: ctx.clone(),
            pool: ctx.serve_pool(),
            port: ctx.extension::<DaemonPort>().map(|port| port.0),
            started: std::time::Instant::now(),
        }
    }
}

/// The rows a caller may read: every project's, or one project's and the global rows.
#[derive(Clone, Copy)]
pub(crate) enum Reach {
    All,
    Confined(Uuid),
}

/// Answers a claimed admin read.
pub(crate) async fn serve(state: Option<&AdminState>, request: Request<Body>) -> Response<Body> {
    let (parts, _body) = request.into_parts();
    let reach = match reach(&parts) {
        Ok(reach) => reach,
        Err(refusal) => return refusal.into_response(),
    };
    let Some(state) = state else {
        return reply(python::hub_unavailable());
    };
    let pairs = query::pairs(parts.uri.query());
    match parts.uri.path() {
        CONFIG => config(state),
        STATS => stats::serve(state.pool.as_deref(), reach, &pairs).await,
        TIMESERIES => tokens::timeseries(state.pool.as_deref(), reach, &pairs).await,
        USAGE => tokens::usage(state.pool.as_deref(), reach, &pairs).await,
        LEDGER => ledger::serve(state.pool.as_deref(), &parts, &pairs).await,
        CURRENT => {
            let started = state
                .ctx
                .extension::<crate::MetricsStarted>()
                .map_or(state.started, |started| started.0);
            metrics::current(
                started,
                state.pool.as_deref(),
                crate::MetricsOwner::from_context(&state.ctx),
            )
            .await
        }
        SNAPSHOTS => metrics::snapshots(state.pool.as_deref(), &pairs).await,
        PROMETHEUS => prometheus::serve(state, &parts).await,
        TRACES => traces::list(state.pool.as_deref(), reach, &pairs).await,
        UNMODELED => observations::unmodeled(state.pool.as_deref(), reach, &pairs).await,
        STATUS => status_route::serve(state, &parts, reach).await,
        path => match trace_id(path) {
            Some(id) => traces::detail(state.pool.as_deref(), reach, id).await,
            None => Refusal::not_found().into_response(),
        },
    }
}

/// The caller's reach, or the refusal an absent or rejected credential gets.
fn reach(parts: &Parts) -> Result<Reach, Refusal> {
    match admission::of(parts) {
        Admission::Rejected(refusal) => Err(refusal.clone()),
        Admission::Unauthenticated => {
            Err(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")))
        }
        Admission::Admitted(Caller::BrowserConfined(confinement)) => {
            // A confinement claim names a project UUID; anything else reads nothing.
            Uuid::parse_str(&confinement.project_id)
                .map(Reach::Confined)
                .map_err(|_| Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden")))
        }
        Admission::Admitted(_) => Ok(Reach::All),
    }
}

/// Python's config projection. Every field is a daemon fact, so nothing here can fail.
fn config(state: &AdminState) -> Response<Body> {
    let started = std::time::Instant::now();
    let test_mode = state
        .ctx
        .config_epoch()
        .active_values
        .get("test_mode")
        .and_then(Value::as_bool)
        == Some(true);
    let config = json!({
        "server": {
            "port": state.port,
            "test_mode": test_mode,
            "running": true,
            "version": env!("CARGO_PKG_VERSION"),
        },
        "features": {"session_manager": true, "mcp_manager": true},
        "endpoints": {
            "mcp": ["/api/mcp/{server_name}/tools/{tool_name}"],
            "sessions": ["/api/sessions/register", "/api/sessions/{id}"],
            "admin": [
                "/api/admin/status",
                "/api/admin/metrics",
                "/api/admin/config",
                "/api/admin/shutdown",
            ],
        },
    });
    let response_time_ms = started.elapsed().as_secs_f64() * 1000.0;
    reply((
        StatusCode::OK,
        json!({"status": "success", "config": config, "response_time_ms": response_time_ms}),
    ))
}

pub(crate) fn reply((status, body): (StatusCode, Value)) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// Python's global 500 body, for a failed query.
pub(crate) fn internal() -> Response<Body> {
    reply(python::internal_500(
        &gobby_core::domain_error::DomainError::new(
            gobby_core::domain_error::DomainErrorClass::Internal,
            "admin read failed",
        ),
    ))
}
