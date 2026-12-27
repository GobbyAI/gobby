//! Native HTTP endpoints for MCP bridge configuration and readiness.

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Method, Request, StatusCode, request::Parts};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use gobby_core::admission::{Admission, Caller, Refusal};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::config::decode_dynamic_segment;
use gobby_core::grant::SESSION_HEADER;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_core::session_lineage::verified_run_session_for_variable_write;
use gobby_core::session_variables::{
    SessionVariableError, SessionVariableMutation, merge_variables_in,
};
use serde_json::{Map, Value, json};
use tower_service::Service as _;
use uuid::Uuid;

use super::rest::WRAPPER_HEADER;
use super::surface::{TERMINAL_CONTEXT_HEADER, session_required};
use crate::front_door::FrontDoorState;
use crate::front_door::proxy::{ForwardError, try_forward};

const READY: &str = "/api/mcp/bridge/ready";
const TIMEOUTS: &str = "/api/mcp/bridge/tool-timeouts";
const TIMEOUT_PREFIX: &str = "mcp_client_proxy.tool_timeouts.";
const READY_VARIABLE: &str = "_mcp_proxy_ready";

pub(crate) struct BridgeFamily;
pub(crate) static MCP_BRIDGE: BridgeFamily = BridgeFamily;

const fn claim(method: Method, path: &'static str) -> RouteClaim {
    RouteClaim {
        method: Some(method),
        path: PathMatch::Exact(path),
        gate: Gate::BeforeRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

static CLAIMS: &[RouteClaim] = &[claim(Method::GET, TIMEOUTS), claim(Method::POST, READY)];

impl RouteFamily<FrontDoorState> for BridgeFamily {
    fn name(&self) -> &'static str {
        "mcp-bridge"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[READY, TIMEOUTS]
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Proxy
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
            .route(TIMEOUTS, get(tool_timeouts))
            .route(READY, post(ready))
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        CLAIMS
    }

    fn claims(&self, parts: &Parts) -> bool {
        CLAIMS
            .iter()
            .any(|claim| claim.matches(&parts.method, parts.uri.path(), false))
    }

    fn serve_claim<'a>(
        &'a self,
        state: &'a FrontDoorState,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response>> {
        Box::pin(async move {
            let response = self.router().with_state(state.clone()).call(request).await;
            Err(response.unwrap_or_else(|never| match never {}))
        })
    }
}

fn admitted(request: &Request<Body>) -> Result<&Caller, Refusal> {
    match request.extensions().get::<Admission>() {
        Some(Admission::Admitted(Caller::BrowserConfined(_))) => {
            Err(Refusal::new(StatusCode::FORBIDDEN, None))
        }
        Some(Admission::Admitted(caller)) => Ok(caller),
        _ => Err(Refusal::new(StatusCode::UNAUTHORIZED, None)),
    }
}

async fn tool_timeouts(State(state): State<FrontDoorState>, request: Request<Body>) -> Response {
    if let Err(refusal) = admitted(&request) {
        return refusal.into_response();
    }
    let epoch = state.context.config_epoch();
    if epoch.revision == 0 {
        return unavailable("Daemon configuration unavailable");
    }
    let timeouts: Map<String, Value> = epoch
        .active_values
        .iter()
        .filter_map(|(key, value)| {
            let tool = decode_dynamic_segment(key.strip_prefix(TIMEOUT_PREFIX)?).ok()?;
            value.is_number().then(|| (tool, value.clone()))
        })
        .collect();
    Json(json!({"success": true, "tool_timeouts": timeouts})).into_response()
}

async fn ready(State(state): State<FrontDoorState>, request: Request<Body>) -> Response {
    let caller = match admitted(&request) {
        Ok(caller) => caller,
        Err(refusal) => return refusal.into_response(),
    };
    let operator = matches!(
        caller,
        Caller::ApiKey { .. } | Caller::Browser { .. } | Caller::BreakGlass
    );
    let headers = request.headers();
    let legacy_context = headers
        .get(SESSION_HEADER)
        .is_some_and(|selector| !selector.is_empty())
        || headers.contains_key(TERMINAL_CONTEXT_HEADER);
    if operator && legacy_context {
        let unresolved = session_required(headers);
        return match try_forward(&state, request).await {
            Ok(response) => response,
            Err(ForwardError::Unavailable) => unresolved,
            Err(error) => error.into_response(&state),
        };
    }
    if operator {
        return if headers.contains_key(WRAPPER_HEADER) {
            session_required(headers)
        } else {
            Json(json!({"success": false, "error": "No session resolved for bridge report"}))
                .into_response()
        };
    }
    let Caller::Agent(claims) = caller else {
        return identity_mismatch();
    };
    let (Ok(session), Ok(project), Ok(machine)) = (
        Uuid::try_parse(&claims.session_id),
        Uuid::try_parse(&claims.project_id),
        Uuid::try_parse(&claims.machine_id),
    ) else {
        return identity_mismatch();
    };
    let Ok(run) = claims
        .agent_run_id
        .as_deref()
        .map(Uuid::try_parse)
        .transpose()
    else {
        return identity_mismatch();
    };
    let Some(pool) = state.context.serve_pool() else {
        return unavailable("Bridge ready write unavailable");
    };
    match mark_ready(&pool, session, project, machine, run).await {
        Ok(Some(session)) => Json(json!({"success": true, "session_id": session})).into_response(),
        Ok(None) => identity_mismatch(),
        Err(_) => unavailable("Bridge ready write unavailable"),
    }
}

async fn mark_ready(
    pool: &Pool,
    session_id: Uuid,
    project_id: Uuid,
    machine_id: Uuid,
    run_id: Option<Uuid>,
) -> Result<Option<Uuid>, SessionVariableError> {
    pool.fenced_transaction(None, async |tx| {
        let target = if let Some(run) = run_id {
            verified_run_session_for_variable_write(tx, run, session_id, project_id, machine_id)
                .await?
        } else {
            tx.acquire_lock(&SessionVariableMutation { session_id })
                .await?;
            tx.query_opt(
                "SELECT id FROM sessions WHERE id = $1 AND project_id = $2 AND machine_id = $3
                 FOR SHARE NOWAIT",
                &[&session_id, &project_id, &machine_id],
            )
            .await?
            .map(|_| session_id)
        };
        let Some(target) = target else {
            return Ok(None);
        };
        let update = Map::from_iter([(READY_VARIABLE.to_owned(), Value::Bool(true))]);
        merge_variables_in(tx, target, &update).await?;
        Ok(Some(target))
    })
    .await
}

fn identity_mismatch() -> Response {
    Refusal::new(StatusCode::UNAUTHORIZED, Some("identity_mismatch")).into_response()
}

fn unavailable(detail: &'static str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"detail": detail})),
    )
        .into_response()
}
