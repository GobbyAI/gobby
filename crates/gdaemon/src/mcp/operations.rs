//! Backend-dependent HTTP operations for the MCP proxy.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Method, Request, StatusCode, request::Parts};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use gobby_core::admission::{Admission, Caller, Refusal};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::mcp::ToolRegistry;
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use serde::Serialize;
use serde_json::json;
use tower_service::Service as _;
use uuid::Uuid;

use super::{external::ExternalBackend, native_tools::NativeTools, registry};
use crate::front_door::FrontDoorState;
use crate::mcp_client::ConnectionStatus;

const STATUS: &str = "/api/mcp/status";
const GLOBAL: Uuid = match Uuid::try_parse(GLOBAL_PROJECT_ID) {
    Ok(id) => id,
    Err(_) => panic!("global project id must be a UUID"),
};

pub(crate) struct OperationsFamily;
pub(crate) static MCP_OPERATIONS: OperationsFamily = OperationsFamily;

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

static CLAIMS: &[RouteClaim] = &[claim(Method::GET, STATUS)];

impl RouteFamily<FrontDoorState> for OperationsFamily {
    fn name(&self) -> &'static str {
        "mcp-operations"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[STATUS]
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Proxy
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new().route(STATUS, get(status))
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

#[derive(Clone, Copy, Serialize)]
struct ServerHealth {
    state: &'static str,
    health: &'static str,
    failures: u32,
}

const CONNECTED: ServerHealth = ServerHealth {
    state: "connected",
    health: "healthy",
    failures: 0,
};

impl From<Option<&ConnectionStatus>> for ServerHealth {
    fn from(connection: Option<&ConnectionStatus>) -> Self {
        let Some(connection) = connection else {
            return Self {
                state: "pending",
                health: "unknown",
                failures: 0,
            };
        };
        if connection.connected {
            return CONNECTED;
        }
        let failures = connection.failed_connects;
        Self {
            state: if failures == 0 {
                "disconnected"
            } else {
                "failed"
            },
            health: match failures {
                5.. => "unhealthy",
                3..=4 => "degraded",
                _ => "unknown",
            },
            failures,
        }
    }
}

#[derive(Serialize)]
struct Status {
    success: bool,
    total_servers: usize,
    connected_servers: usize,
    cached_tools: usize,
    server_health: BTreeMap<String, ServerHealth>,
}

impl Status {
    fn from_inventory(
        internal: &ToolRegistry,
        external: impl IntoIterator<Item = (Uuid, String)>,
        connections: &[ConnectionStatus],
    ) -> Self {
        let mut status = Self {
            success: true,
            total_servers: 0,
            connected_servers: 0,
            cached_tools: 0,
            server_health: BTreeMap::new(),
        };
        for (name, _) in internal.servers() {
            status.total_servers += 1;
            status.connected_servers += 1;
            status.cached_tools += internal.tools(name).count();
            status.server_health.insert(name.to_owned(), CONNECTED);
        }

        let by_id: BTreeMap<_, _> = connections
            .iter()
            .filter_map(|connection| {
                Uuid::try_parse(&connection.server_id)
                    .ok()
                    .map(|id| (id, connection))
            })
            .collect();
        for (id, name) in external {
            let connection = by_id.get(&id).copied();
            status.total_servers += 1;
            status.connected_servers += usize::from(connection.is_some_and(|row| row.connected));
            status.server_health.insert(name, connection.into());
        }
        status
    }
}

async fn status(State(state): State<FrontDoorState>, request: Request<Body>) -> Response {
    let project = match request.extensions().get::<Admission>() {
        Some(Admission::Admitted(Caller::Agent(claims))) => {
            match Uuid::try_parse(&claims.project_id) {
                Ok(project) => project,
                Err(_) => {
                    return Refusal::new(StatusCode::FORBIDDEN, None).into_response();
                }
            }
        }
        Some(Admission::Admitted(
            Caller::ApiKey { .. } | Caller::BreakGlass | Caller::Browser { .. },
        )) => GLOBAL,
        Some(Admission::Admitted(_)) => {
            return Refusal::new(StatusCode::FORBIDDEN, None).into_response();
        }
        _ => return Refusal::new(StatusCode::UNAUTHORIZED, None).into_response(),
    };
    let (Some(pool), Some(external), Some(internal)) = (
        state.context.serve_pool(),
        state.context.extension::<ExternalBackend>(),
        state.context.extension::<NativeTools>(),
    ) else {
        return unavailable();
    };
    let Ok(servers) = registry::list_runtime(&pool, project, true).await else {
        return unavailable();
    };
    let visible = servers.into_iter().map(|server| (server.id, server.name));
    Json(Status::from_inventory(
        internal.registry(),
        visible,
        &external.status(),
    ))
    .into_response()
}

fn unavailable() -> Response {
    Json(json!({"success": false, "error": "MCP operations unavailable"})).into_response()
}
