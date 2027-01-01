//! Backend-dependent HTTP operations for the MCP proxy.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{Method, Request, request::Parts};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_obs::status::{ExternalMcpStatus as _, McpConnection};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tower_service::Service as _;
use uuid::Uuid;

use super::external::{ExternalBackend, ToolVectors, failure_text, refresh_budget};
use super::native_tools::NativeTools;
use super::registry::management::{
    BODY_LIMIT, GLOBAL, RequestScope, request_scope, respond, scope_label,
};
use super::registry::{self, ServerRow, write::ToolChanges};
use crate::front_door::FrontDoorState;

const STATUS: &str = "/api/mcp/status";
const REFRESH: &str = "/api/mcp/refresh";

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

static CLAIMS: &[RouteClaim] = &[claim(Method::GET, STATUS), claim(Method::POST, REFRESH)];

impl RouteFamily<FrontDoorState> for OperationsFamily {
    fn name(&self) -> &'static str {
        "mcp-operations"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[STATUS, REFRESH]
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
            .route(STATUS, get(status))
            .route(REFRESH, post(refresh))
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

/// What both operations need; absent until the external backend is bound.
struct Services {
    pool: Arc<Pool>,
    external: Arc<ExternalBackend>,
    internal: Arc<NativeTools>,
}

impl Services {
    fn bound(state: &FrontDoorState) -> Option<Self> {
        Some(Self {
            pool: state.context.serve_pool()?,
            external: state.context.extension()?,
            internal: state.context.extension()?,
        })
    }
}

#[derive(Clone, Copy, Serialize)]
struct ServerHealth {
    state: &'static str,
    health: &'static str,
    failures: u32,
}

impl From<Option<McpConnection>> for ServerHealth {
    fn from(connection: Option<McpConnection>) -> Self {
        connection.map_or(
            Self {
                state: "pending",
                health: "unknown",
                failures: 0,
            },
            |connection| Self {
                state: connection.state(),
                health: connection.health(),
                failures: connection.failed_connects,
            },
        )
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

async fn status(State(state): State<FrontDoorState>, request: Request<Body>) -> Response {
    let (parts, _) = request.into_parts();
    let pool = state.context.serve_pool();
    let scope = match request_scope(pool.as_deref(), &parts, Map::new()).await {
        Ok(scope) => scope,
        Err(refusal) => return respond(refusal),
    };
    let Some(services) = Services::bound(&state) else {
        return failed("MCP operations unavailable");
    };
    let Ok(servers) = registry::list_runtime(&services.pool, scope.project, true).await else {
        return failed("MCP operations unavailable");
    };
    let mut status = Status {
        success: true,
        total_servers: 0,
        connected_servers: 0,
        cached_tools: 0,
        server_health: BTreeMap::new(),
    };
    let internal = services.internal.registry();
    for (name, _) in internal.servers() {
        status.total_servers += 1;
        status.connected_servers += 1;
        status.cached_tools += internal.tools(name).count();
        let connected = McpConnection {
            connected: true,
            ..McpConnection::default()
        };
        status
            .server_health
            .insert(name.to_owned(), Some(connected).into());
    }
    let connections = services.external.connections();
    for server in servers {
        let connection = connections.get(&server.id).copied();
        status.total_servers += 1;
        status.connected_servers += usize::from(connection.is_some_and(|live| live.connected));
        status.server_health.insert(server.name, connection.into());
    }
    Json(status).into_response()
}

/// The servers a refresh was asked for. A server ID never names an internal server.
struct Wanted {
    name: Option<String>,
    id: Option<String>,
    force: bool,
}

async fn refresh(State(state): State<FrontDoorState>, request: Request<Body>) -> Response {
    let (parts, body) = request.into_parts();
    let values = match to_bytes(body, BODY_LIMIT).await {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes),
        Err(_) => return failed("Invalid MCP refresh request body"),
    };
    let values = match values {
        Ok(Value::Object(values)) => values,
        Ok(_) => Map::new(),
        Err(_) => return failed("Invalid MCP refresh request body"),
    };
    let text = |key: &str| {
        let value = values.get(key)?.as_str()?;
        (!value.is_empty()).then(|| value.to_owned())
    };
    let wanted = Wanted {
        name: text("server"),
        id: text("server_id"),
        force: values.get("force") == Some(&Value::Bool(true)),
    };
    let pool = state.context.serve_pool();
    let scope = match request_scope(pool.as_deref(), &parts, values).await {
        Ok(scope) => scope,
        Err(refusal) => return respond(refusal),
    };
    let Some(services) = Services::bound(&state) else {
        return failed("MCP operations unavailable");
    };
    let vectors = state.context.extension::<Arc<dyn ToolVectors>>();
    let budget = refresh_budget(&state.context.config_epoch());
    // A caller that leaves must not end the work between the stored inventory and its vectors:
    // the next refresh would find those tools unchanged and never write them.
    let work =
        tokio::spawn(
            async move { run(&services, vectors.as_deref(), scope, wanted, budget).await },
        );
    match work.await {
        Ok(Ok(body)) => Json(body).into_response(),
        _ => failed("MCP operations unavailable"),
    }
}

/// One server's counts, in Python's keys.
#[derive(Default)]
struct Counts {
    new: usize,
    changed: usize,
    unchanged: usize,
    removed: usize,
    embeddings: usize,
}

async fn run(
    services: &Services,
    vectors: Option<&Arc<dyn ToolVectors>>,
    scope: RequestScope,
    wanted: Wanted,
    budget: Duration,
) -> anyhow::Result<Value> {
    let mut by_server = Map::new();
    let mut total = Counts::default();
    let mut processed = 0;
    let mut record = |key: String, name: &str, label: &str, counts: Counts| {
        by_server.insert(
            key,
            json!({"new": counts.new, "changed": counts.changed, "unchanged": counts.unchanged,
                "removed": counts.removed, "embeddings": counts.embeddings,
                "name": name, "scope": label}),
        );
        processed += 1;
        total.new += counts.new;
        total.changed += counts.changed;
        total.unchanged += counts.unchanged;
        total.removed += counts.removed;
        total.embeddings += counts.embeddings;
    };

    let mut found = false;
    let internal = services.internal.registry();
    for (name, _) in internal.servers() {
        if wanted.id.is_some() || wanted.name.as_deref().is_some_and(|wanted| wanted != name) {
            continue;
        }
        found = true;
        // Compiled in, so nothing can have changed; the serving rebuild owns their vectors.
        let tools = internal.tools(name).count();
        let mut counts = Counts::default();
        *(if wanted.force {
            &mut counts.new
        } else {
            &mut counts.unchanged
        }) = tools;
        record(name.to_owned(), name, "project", counts);
    }

    let mut errors = Vec::new();
    for server in targets(&services.pool, scope.project, &wanted).await? {
        found = true;
        let key = server.id.to_string();
        let label = scope_label(server.project_id);
        let changes = if server.enabled {
            services
                .external
                .refresh_as(scope.project, &key, budget, scope.oauth_operator)
                .await
                .map_err(|error| failure_text(&error))
        } else {
            Err("server_disabled".into())
        };
        match changes {
            Ok(changes) => {
                let counts = store_vectors(vectors, &server, changes, wanted.force).await;
                record(key, &server.name, label, counts);
            }
            Err(error) => errors.push((
                key,
                json!({"error": error, "name": server.name, "scope": label}),
            )),
        }
    }
    by_server.extend(errors);

    if !found && let Some(name) = wanted.id.or(wanted.name) {
        let searched = if scope.project == GLOBAL {
            "global scope".to_owned()
        } else {
            format!("project {} and global scope", scope.project)
        };
        return Ok(json!({
            "success": false,
            "error": format!("Unknown MCP server: '{name}' (searched {searched})"),
            "error_code": "unknown_server",
        }));
    }
    Ok(json!({
        "success": true,
        "force": wanted.force,
        "stats": {
            "servers_processed": processed,
            "tools_new": total.new,
            "tools_changed": total.changed,
            "tools_unchanged": total.unchanged,
            "tools_removed": total.removed,
            "embeddings_generated": total.embeddings,
            "by_server": by_server,
        },
    }))
}

/// The external servers to refresh, all of them visible from `project`.
async fn targets(pool: &Pool, project: Uuid, wanted: &Wanted) -> anyhow::Result<Vec<ServerRow>> {
    let row = match (&wanted.id, &wanted.name) {
        (Some(id), name) => match Uuid::try_parse(id) {
            Ok(id) => registry::get_by_id(pool, project, id)
                .await?
                .filter(|row| name.as_ref().is_none_or(|name| row.name == *name)),
            Err(_) => None,
        },
        (None, Some(name)) => registry::resolve(pool, project, name).await?,
        (None, None) => return registry::list_runtime(pool, project, true).await,
    };
    Ok(row.into_iter().collect())
}

/// Writes the vectors of the new and changed tools, or of all with `force`.
async fn store_vectors(
    vectors: Option<&Arc<dyn ToolVectors>>,
    server: &ServerRow,
    changes: ToolChanges,
    force: bool,
) -> Counts {
    let ToolChanges {
        mut new,
        mut changed,
        mut unchanged,
        removed,
    } = changes;
    if force {
        new.append(&mut changed);
        new.append(&mut unchanged);
    }
    let mut counts = Counts {
        new: new.len(),
        changed: changed.len(),
        unchanged: unchanged.len(),
        removed,
        embeddings: 0,
    };
    if let Some(vectors) = vectors {
        for tool in new.into_iter().chain(changed) {
            match vectors.write(server.project_id, tool).await {
                Ok(()) => counts.embeddings += 1,
                Err(error) => {
                    tracing::warn!(server = %server.id, %tool, %error, "tool vector not written");
                }
            }
        }
    }
    counts
}

fn failed(error: &str) -> Response {
    Json(json!({"success": false, "error": error})).into_response()
}
