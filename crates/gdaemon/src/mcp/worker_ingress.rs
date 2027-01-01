//! External tool effects already authorized by the supervised worker's policy path.

use std::net::SocketAddr;

use axum::Json;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim};
use gobby_terminals::write_api::Fence;
use gobby_workflows::engine::driver::SessionBinding;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::front_door::FrontDoorState;
use crate::front_door::ws;

use super::authority::{AuthorizedScope, EffectAuthority};
use super::dispatch::{CallContext, CanonicalCall};
use super::external::ExternalBackend;
use super::registry::{self, ServerRow};
use super::runtime::NativeRuntime;
use super::surface::{Read, read_capped, too_large};

pub(super) const PATH: &str = "/api/internal/mcp-worker";
pub(super) const CLAIM: RouteClaim = RouteClaim {
    method: None,
    path: PathMatch::Exact(PATH),
    gate: Gate::AfterRefusal,
    credential: Credential::Unchecked,
    peer: PeerRule::Any,
    kind: Kind::Any,
};

#[derive(Deserialize)]
struct Wire {
    project_id: Uuid,
    session_id: Option<Uuid>,
    pipeline_execution_id: Option<Uuid>,
    server_id: Uuid,
    server_name: String,
    tool_name: String,
    #[serde(flatten)]
    operation: Operation,
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
enum Operation {
    Schema,
    Call {
        arguments: Map<String, Value>,
        timeout: Option<f64>,
    },
}

pub(super) async fn serve(
    state: &FrontDoorState,
    peer: SocketAddr,
    request: Request<Body>,
) -> Response {
    let Some(worker) = state.native_ws.worker_fence(request.headers(), peer) else {
        return refused();
    };
    if request.method() != Method::POST || ws::is_upgrade(request.headers()) {
        return failure(StatusCode::METHOD_NOT_ALLOWED, "Expected a worker MCP POST");
    }
    let bytes = match read_capped(request.into_body()).await {
        Read::Whole { bytes, .. } => bytes,
        Read::TooLarge => return too_large(),
        Read::Broken(_) => return failure(StatusCode::BAD_REQUEST, "Invalid worker MCP body"),
    };
    let Ok(wire) = serde_json::from_slice::<Wire>(&bytes) else {
        return failure(StatusCode::BAD_REQUEST, "Invalid worker MCP request");
    };
    let Some(pool) = state.context.serve_pool() else {
        return unavailable();
    };
    let Some((server, context)) = bind(&pool, &wire, worker).await else {
        return refused();
    };
    let Some(runtime) = state.context.extension::<NativeRuntime>() else {
        return unavailable();
    };
    let Some(external) = runtime
        .tools()
        .and_then(|tools| tools.external_for(&server.name))
    else {
        return unavailable();
    };
    match wire.operation {
        Operation::Schema => schema(external, &pool, &server, &wire, &context).await,
        Operation::Call { arguments, timeout } => {
            let call = CanonicalCall {
                server: server.id.to_string(),
                tool: wire.tool_name,
                arguments,
            };
            let result = external
                .worker_call(&context, &server, &call, timeout)
                .await;
            Json(result.unwrap_or_else(|error| {
                error.reply(&CanonicalCall {
                    server: server.name,
                    ..call
                })
            }))
            .into_response()
        }
    }
}

async fn bind(pool: &Pool, wire: &Wire, worker: Fence) -> Option<(ServerRow, CallContext)> {
    let session_id = wire.session_id?;
    let project_id = wire.project_id;
    if wire.tool_name.is_empty() || !worker.holds() {
        return None;
    }
    let db = pool.get().await.ok()?;
    let session = db.query_opt(
        "SELECT machine_id, source, external_id FROM sessions WHERE id = $1 AND project_id = $2",
        &[&session_id, &project_id],
    ).await.ok()??;
    if let Some(execution) = wire.pipeline_execution_id {
        db.query_opt(
            "SELECT id FROM pipeline_executions
             WHERE id = $1 AND session_id = $2 AND project_id = $3 AND status = 'running'",
            &[&execution, &session_id, &project_id],
        )
        .await
        .ok()??;
    }
    drop(db);
    let authority = EffectAuthority::hook_session(
        pool,
        &SessionBinding {
            session_id,
            project_id,
            machine_id: session.try_get(0).ok()?,
            source: session.try_get(1).ok()?,
            external_id: session.try_get(2).ok()?,
            agent_matches: false,
        },
    )
    .await?;
    let server = registry::resolve(pool, project_id, &wire.server_name)
        .await
        .ok()??;
    if server.id != wire.server_id
        || server.name != wire.server_name
        || !server.enabled
        || !worker.holds()
    {
        return None;
    }
    let session_id = session_id.to_string();
    let project_id = project_id.to_string();
    let scope = AuthorizedScope::new(
        authority.clone(),
        Some(session_id.clone()),
        Some(project_id.clone()),
        Some(project_id.clone()),
    );
    let mut context = CallContext::new(session_id, Some(project_id)).with_authority(authority);
    context.authorized_scope.set(scope).ok()?;
    context.worker_fence = Some(worker);
    Some((server, context))
}

async fn schema(
    external: &ExternalBackend,
    pool: &Pool,
    server: &ServerRow,
    wire: &Wire,
    context: &CallContext,
) -> Response {
    let Some(worker) = context.worker_fence.as_ref() else {
        return refused();
    };
    let read = || {
        registry::cached_input_schema(
            pool,
            wire.project_id,
            server.id,
            &server.name,
            &wire.tool_name,
        )
    };
    let input = match read().await {
        Ok(Some(input)) => Some(input),
        Ok(None) if worker.holds() => {
            if external
                .worker_refresh(wire.project_id, server, worker)
                .await
                .is_err()
            {
                return unavailable();
            }
            match read().await {
                Ok(input) => input,
                Err(_) => return unavailable(),
            }
        }
        Ok(None) => return refused(),
        Err(_) => return unavailable(),
    };
    if !worker.holds() {
        return refused();
    }
    match input {
        Some(input) => Json(json!({"success": true, "tool": {"name": wire.tool_name, "inputSchema": input}})).into_response(),
        None => Json(json!({"success": false, "error": "External MCP tool not found", "error_code": "TOOL_NOT_FOUND"})).into_response(),
    }
}

fn failure(status: StatusCode, error: &'static str) -> Response {
    (status, Json(json!({"success": false, "error": error}))).into_response()
}

fn refused() -> Response {
    failure(StatusCode::FORBIDDEN, "Worker MCP scope refused")
}

fn unavailable() -> Response {
    failure(
        StatusCode::SERVICE_UNAVAILABLE,
        "Native external MCP owner unavailable",
    )
}
