//! The dormant native MCP discovery reads and the embed route that fills their vectors.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, Response, StatusCode};
use axum::response::IntoResponse;
use axum::{Json, Router};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::config::mcp_discovery;
use gobby_core::family::{ConfigEpoch, FamilyContext};
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use serde_json::{Map, Value, json};

use super::compat_client::REQUEST_MAX_BYTES;
use super::completion::Finish;
use super::intercept::Call;
use super::session::ProbeOutcome;
use super::surface::{Read, read_capped_to};
use crate::front_door::request_path;
use crate::front_door::{FrontDoorState, routes::RouteTable, ws};

mod service;

const FAMILY: &str = "mcp_discovery";
const SEARCH: &str = "/api/mcp/tools/search";
const RECOMMEND: &str = "/api/mcp/tools/recommend";
const EMBED: &str = "/api/mcp/tools/embed";

#[derive(Clone)]
struct DiscoverySelected(Arc<FamilyContext>);

/// Carry the actual selector to both dispatch paths.
pub(crate) fn mark_gateway_request(
    table: &RouteTable,
    context: &Arc<FamilyContext>,
    request: &mut Request<Body>,
) {
    if request.method() == Method::POST
        && table.claim_owner(&Method::POST, SEARCH, false) == Some(FAMILY)
    {
        request
            .extensions_mut()
            .insert(DiscoverySelected(Arc::clone(context)));
    }
}

pub(super) fn selected(parts: &axum::http::request::Parts) -> Option<Arc<FamilyContext>> {
    parts
        .extensions
        .get::<DiscoverySelected>()
        .map(|marker| Arc::clone(&marker.0))
}

static CLAIMS: &[RouteClaim] = &[post(SEARCH), post(RECOMMEND), post(EMBED)];

const fn post(path: &'static str) -> RouteClaim {
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

pub(super) struct DiscoverySurface;

impl RouteFamily<FrontDoorState> for DiscoverySurface {
    fn name(&self) -> &'static str {
        FAMILY
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Proxy
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        CLAIMS
    }

    fn claim_enabled(&self, state: &FrontDoorState) -> bool {
        !state.ws_listener
    }

    fn serve_claim<'a>(
        &'a self,
        state: &'a FrontDoorState,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            if ws::is_upgrade(request.headers()) {
                return Ok(request);
            }
            Err(serve(state, request).await)
        })
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Search,
    Recommend,
}

impl Operation {
    fn input_key(self) -> &'static str {
        match self {
            Self::Search => "query",
            Self::Recommend => "task_description",
        }
    }
}

fn input(operation: Operation, body: &Value) -> Option<&str> {
    body.get(operation.input_key())
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

pub(super) async fn gateway_read(
    call: &Call<'_>,
    id: &Value,
    name: &str,
    mut arguments: Map<String, Value>,
) -> Option<Response<Body>> {
    let DiscoverySelected(context) = call.parts.extensions.get::<DiscoverySelected>()?;
    let operation = match name {
        "search_tools" => Operation::Search,
        "recommend_tools" => Operation::Recommend,
        _ => return None,
    };
    let ProbeOutcome::Proceed(ticket) = call.table.probe(call.parts, call.session).await else {
        return None;
    };
    let _effect = call.table.fence(&ticket).await.ok()?;
    if let Some(server) = arguments.remove("server_name") {
        arguments.insert("server".into(), server);
    }
    let body = Value::Object(arguments);
    let response = match input(operation, &body) {
        Some(query) => service::read_for_caller(context, call.parts, operation, query, &body).await,
        None => {
            json!({"success": false, "error": format!("Required field: {}", operation.input_key())})
        }
    };
    Some(super::discovery::answer(id, call.session, response))
}

pub(super) async fn enrich_failure(
    context: Option<&FamilyContext>,
    registry: &gobby_core::mcp::ToolRegistry,
    finish: &Finish<'_>,
    result: &mut Value,
) {
    let Some(context) = context else {
        return;
    };
    let project = match finish.context.authorized_scope.get() {
        Some(scope) if scope.check_dispatched(&finish.dispatched_pair).is_ok() => {
            scope.project_id()
        }
        Some(_) => return,
        None => finish.context.project_id.as_deref(),
    };
    let Some(project) = project.and_then(|value| uuid::Uuid::parse_str(value).ok()) else {
        return;
    };
    if result.get("success") != Some(&Value::Bool(false))
        || matches!(
            result.get("error_code").and_then(Value::as_str),
            Some("CANCELLED" | "TIMEOUT" | "DISPATCH_UNKNOWN")
        )
        || !result
            .get("fallback_suggestions")
            .is_some_and(Value::is_array)
    {
        return;
    }
    let (server, tool) = (&finish.fin.server, &finish.fin.tool);
    let description = registry.tool(server, tool).map(|tool| tool.description());
    let epoch = context.config_epoch();
    let deadline = finish.context.policy_deadline(fallback_timeout(&epoch));
    if let Some(suggestions) = bounded_fallback(
        context,
        &epoch,
        project,
        server,
        tool,
        description,
        deadline,
    )
    .await
    {
        result["fallback_suggestions"] = suggestions;
    }
}

pub(super) async fn enrich_remote_failure(
    context: Option<&FamilyContext>,
    scope: &super::authority::AuthorizedScope,
    call: &super::dispatch::CanonicalCall,
    deadline: tokio::time::Instant,
    result: &mut Value,
) {
    if result.get("isError").and_then(Value::as_bool) != Some(true)
        || result.get("_meta").is_some_and(|meta| {
            !meta.is_object() || meta.get("gobby/fallback_suggestions").is_some()
        })
    {
        return;
    }
    if let Some(suggestions) = remote_suggestions(context, scope, call, deadline).await
        && suggestions.as_array().is_some_and(|rows| !rows.is_empty())
    {
        result["_meta"]["gobby/fallback_suggestions"] = suggestions;
    }
}

pub(super) async fn remote_suggestions(
    context: Option<&FamilyContext>,
    scope: &super::authority::AuthorizedScope,
    call: &super::dispatch::CanonicalCall,
    deadline: tokio::time::Instant,
) -> Option<Value> {
    let context = context?;
    let project = scope.project_id()?.parse().ok()?;
    let epoch = context.config_epoch();
    let deadline = deadline.min(tokio::time::Instant::now() + fallback_timeout(&epoch));
    // Upstream error text can contain private tool data. Search with the tool identity.
    bounded_fallback(
        context,
        &epoch,
        project,
        &call.server,
        &call.tool,
        None,
        deadline,
    )
    .await
}

fn fallback_timeout(epoch: &ConfigEpoch) -> std::time::Duration {
    mcp_discovery::failure_suggestion_timeout(
        epoch
            .active_values
            .get(mcp_discovery::FAILURE_SUGGESTION_TIMEOUT_MS),
    )
}

async fn bounded_fallback(
    context: &FamilyContext,
    epoch: &ConfigEpoch,
    project: uuid::Uuid,
    server: &str,
    tool: &str,
    description: Option<&str>,
    deadline: tokio::time::Instant,
) -> Option<Value> {
    tokio::time::timeout_at(
        deadline,
        service::fallback(
            context,
            epoch,
            project,
            server,
            tool,
            description,
            deadline.into_std(),
        ),
    )
    .await
    .ok()
}

async fn serve(state: &FrontDoorState, request: Request<Body>) -> Response<Body> {
    let operation = match request_path::of(&request).as_ref() {
        SEARCH => Some(Operation::Search),
        RECOMMEND => Some(Operation::Recommend),
        _ => None,
    };
    let (head, body) = request.into_parts();
    let bytes = match read_capped_to(body, REQUEST_MAX_BYTES).await {
        Read::Whole { bytes, .. } => bytes,
        Read::TooLarge => return super::rest_shapes::body_too_large(),
        Read::Broken(_) => {
            return Json(json!({"success": false, "error": "Could not read request"}))
                .into_response();
        }
    };
    let body: Value = match serde_json::from_slice(&bytes) {
        Ok(body) => body,
        Err(error) => {
            return Json(json!({
                "success": false,
                "error": "Malformed JSON",
                "message": error.to_string(),
            }))
            .into_response();
        }
    };
    let Some(operation) = operation else {
        return Json(service::embed_for_caller(&state.context, &head, &body).await).into_response();
    };
    let Some(query) = input(operation, &body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": {
                "success": false,
                "error": format!("Required field: {}", operation.input_key()),
            }})),
        )
            .into_response();
    };
    Json(service::read_for_caller(&state.context, &head, operation, query, &body).await)
        .into_response()
}
