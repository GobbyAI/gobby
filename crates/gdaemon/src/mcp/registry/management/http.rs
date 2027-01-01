use std::net::SocketAddr;

use axum::body::{Body, to_bytes};
use axum::extract::{Path, State};
use axum::http::{Method, Request, StatusCode, request::Parts};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use gobby_core::admission::{Admission, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use serde_json::{Map, Value, json};
use tower_service::Service as _;
use uuid::Uuid;

use super::super::template_list;
use super::{
    Actor, GLOBAL, Operation, Reply, Service, Surface, authorize, store, validate, value_text,
};
use crate::front_door::FrontDoorState;

const COLLECTION: &str = "/api/mcp/servers";
const ITEM: &str = "/api/mcp/servers/{name}";
const ITEM_CLAIM: &str = "/api/mcp/servers/{}";
const IMPORT: &str = "/api/mcp/servers/import";
pub(in crate::mcp) const BODY_LIMIT: usize = 2 * 1024 * 1024;

/// The project a status or refresh request reaches, together with the global scope.
pub(in crate::mcp) struct RequestScope {
    pub project: Uuid,
    /// The caller may use the operator's stored server authorizations.
    pub oauth_operator: bool,
}

/// Takes the project from the verified caller. Only an unconfined operator may name another
/// one, by body, query or project header; without a name it reaches the global servers.
pub(in crate::mcp) async fn request_scope(
    pool: Option<&Pool>,
    parts: &Parts,
    mut values: Map<String, Value>,
) -> Result<RequestScope, Reply> {
    let actor = match parts.extensions.get::<Admission>() {
        // Only here: the management routes stay closed to a confined browser.
        Some(Admission::Admitted(Caller::BrowserConfined(confinement))) => {
            Uuid::try_parse(&confinement.project_id)
                .ok()
                .map(Actor::Project)
        }
        Some(Admission::Admitted(caller)) => Actor::http(caller),
        _ => None,
    };
    let actor = authorize(actor, Operation::List)?;
    query_selectors(parts, &mut values);
    if value_text(&values, "project_id").is_none()
        && value_text(&values, "scope") != Some("global")
        && let Some(project) = template_list::project_header(&parts.headers)
    {
        values.insert("project_id".to_owned(), Value::String(project));
    }
    let project = Service::project(actor, None, &values)?;
    if actor.is_operator() && project != GLOBAL {
        let Some(pool) = pool else {
            return Err(Reply::unavailable());
        };
        match store::project_exists(pool, project).await {
            Ok(true) => {}
            Ok(false) => return Err(Reply::unresolved_project()),
            Err(_) => return Err(Reply::unavailable()),
        }
    }
    Ok(RequestScope {
        project,
        oauth_operator: actor == Actor::Operator,
    })
}

/// Query selectors fill what the body leaves open.
fn query_selectors(parts: &Parts, values: &mut Map<String, Value>) {
    let Some(query) = parts.uri.query() else {
        return;
    };
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        if matches!(key.as_ref(), "project_id" | "scope") {
            values
                .entry(key.into_owned())
                .or_insert_with(|| Value::String(value.into_owned()));
        }
    }
}

pub(crate) struct RegistryFamily;
pub(crate) static MCP_REGISTRY: RegistryFamily = RegistryFamily;

const fn claim(method: Method, path: PathMatch) -> RouteClaim {
    RouteClaim {
        method: Some(method),
        path,
        gate: Gate::BeforeRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

static CLAIMS: &[RouteClaim] = &[
    claim(Method::GET, PathMatch::Exact(COLLECTION)),
    claim(Method::POST, PathMatch::Exact(COLLECTION)),
    claim(Method::POST, PathMatch::Exact(IMPORT)),
    claim(Method::PUT, PathMatch::Template(ITEM_CLAIM)),
    claim(Method::PATCH, PathMatch::Template(ITEM_CLAIM)),
    claim(Method::DELETE, PathMatch::Template(ITEM_CLAIM)),
];

impl RouteFamily<FrontDoorState> for RegistryFamily {
    fn name(&self) -> &'static str {
        "mcp-registry"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[COLLECTION]
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
            .route(COLLECTION, get(list).post(add))
            .route(ITEM, put(item).patch(item).delete(item).post(import))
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

async fn list(State(state): State<FrontDoorState>, request: Request<Body>) -> Response {
    handle(state, Operation::List, String::new(), request).await
}

async fn add(State(state): State<FrontDoorState>, request: Request<Body>) -> Response {
    handle(state, Operation::Add, String::new(), request).await
}

async fn import(
    State(state): State<FrontDoorState>,
    Path(name): Path<String>,
    request: Request<Body>,
) -> Response {
    if name != "import" {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    handle(state, Operation::Import, String::new(), request).await
}

async fn item(
    State(state): State<FrontDoorState>,
    Path(name): Path<String>,
    request: Request<Body>,
) -> Response {
    let operation = match *request.method() {
        Method::PUT => Operation::Update,
        Method::PATCH => Operation::Patch,
        Method::DELETE => Operation::Remove,
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    };
    handle(state, operation, name, request).await
}

async fn handle(
    state: FrontDoorState,
    operation: Operation,
    name: String,
    request: Request<Body>,
) -> Response {
    let (parts, body) = request.into_parts();
    let actor = match parts.extensions.get::<Admission>() {
        Some(Admission::Admitted(caller)) => Actor::http(caller),
        _ => None,
    };
    let actor = match authorize(actor, operation) {
        Ok(actor) => actor,
        Err(reply) => return respond(reply),
    };
    let mut values = if matches!(operation, Operation::List | Operation::Remove) {
        Map::new()
    } else {
        match to_bytes(body, BODY_LIMIT).await {
            Ok(bytes) => match serde_json::from_slice::<Map<String, Value>>(&bytes) {
                Ok(values) => values,
                Err(_) => return respond(Reply::invalid("Expected a JSON object")),
            },
            Err(_) => return respond(Reply::invalid("Invalid MCP registry request body")),
        }
    };
    query_selectors(&parts, &mut values);
    if let Err(reply) = validate(operation, &name, &values) {
        return respond(reply);
    }
    let fallback = if actor.is_operator()
        && value_text(&values, "project_id").is_none()
        && value_text(&values, "scope") != Some("global")
    {
        match template_list::project_header(&parts.headers)
            .as_deref()
            .map(Uuid::try_parse)
            .transpose()
        {
            Ok(project) => project,
            Err(_) => return respond(Reply::unresolved_project()),
        }
    } else {
        None
    };
    let Some(pool) = state.context.serve_pool() else {
        return respond(Reply::unavailable());
    };
    let service = Service {
        pool,
        lifecycle: state.context.extension(),
        external: state.context.extension(),
        epoch: Some(state.context.config_epoch()),
        model: state.context.extension(),
        registry: state.context.extension(),
    };
    let event_name = match operation {
        Operation::Add => value_text(&values, "name").unwrap_or_default().to_owned(),
        Operation::Import => "bulk".to_owned(),
        _ => name.clone(),
    };
    let reply = service
        .execute(operation, Surface::Http, actor, fallback, name, values)
        .await;
    if let Some(event) = registry_event(operation, &reply) {
        let frame = json!({
            "type": "mcp_event",
            "event": event,
            "server_name": event_name,
            "timestamp": chrono::Utc::now().to_rfc3339(),
        });
        if state
            .context
            .publisher()
            .publish_frames(&frame, vec![frame.to_string()])
            .is_err()
        {
            tracing::debug!(target: "gobby.mcp", "Could not publish MCP registry event");
        }
    }
    respond(reply)
}

fn registry_event(operation: Operation, reply: &Reply) -> Option<&'static str> {
    if reply.body["success"] != true {
        return None;
    }
    match operation {
        Operation::Add => Some("server_added"),
        Operation::Update | Operation::Patch => Some("server_updated"),
        Operation::Remove => Some("server_removed"),
        Operation::Import
            if reply.body["imported"]
                .as_array()
                .is_some_and(|imported| !imported.is_empty()) =>
        {
            Some("server_imported")
        }
        Operation::Import | Operation::List => None,
    }
}

pub(in crate::mcp) fn respond(reply: Reply) -> Response {
    (reply.status, Json(reply.body)).into_response()
}
