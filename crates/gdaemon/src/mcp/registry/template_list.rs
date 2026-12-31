//! `GET /api/mcp/templates` on the native mount, dormant.
//!
//! Two claim rows on the gateway surface take the path. A `GET` is bound when the family
//! context holds [`NativeTemplateList`]; nothing in serve installs that extension yet, so
//! every request relays to Python unchanged. A caller a class B cookie confines always
//! relays, as it did before the path was claimed. Any other bound `GET` never reaches
//! Python: with no serve pool, or when the hub fails the listing, it answers Python's 503;
//! a project header Postgres would not read as an id answers Python's generic 500; and the
//! gateway surface refuses one marked as an upgrade, since Python could serve that as a
//! plain `GET`. Ids are read as Postgres reads them. A listing carries only the seven public
//! fields of each parameter, typed, for every definition: where the parser refuses one,
//! Python lists the raw params (a named difference: defaults, secret defaults, per-choice
//! values and unknown metadata never leave). A definition is read as Python's storage reads
//! it: an object as stored, or the object a string encodes. Any other definition, a list
//! included, lists empty public metadata and keeps its row, where Python fails the whole
//! listing (a second named difference). A malformed header answers the 500 before any pool
//! checkout, so it holds while the hub is out of reach, where Python answers 503 (a third).
//! No stored definition sends a bound listing to Python.

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, Response, StatusCode};
use gobby_core::admission::py_strip;
use gobby_core::postgres_pool::Pool;
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_core::route_family::{Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::front_door::health::json_response;
use crate::front_door::{FrontDoorState, proxy, request_path};
use crate::mcp::confined_lists;

/// `GET /api/mcp/templates`.
pub const TEMPLATES_PATH: &str = "/api/mcp/templates";

/// Binds the native answer. Serve does not install it yet.
pub struct NativeTemplateList;

/// The global project, which always exists.
const GLOBAL: Uuid = match Uuid::try_parse(GLOBAL_PROJECT_ID) {
    Ok(id) => id,
    Err(_) => panic!("the global project id is a UUID"),
};

/// A templates row: after the refusal gate and authentication, from any peer.
const fn row(method: Option<Method>, kind: Kind) -> RouteClaim {
    RouteClaim {
        method,
        path: PathMatch::Exact(TEMPLATES_PATH),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind,
    }
}

/// The path's upgrade-only row, then its `GET` row.
pub static CLAIMS: &[RouteClaim] = &[
    row(None, Kind::UpgradeOnly),
    row(Some(Method::GET), Kind::Any),
];

/// Whether a request that is not an upgrade is one a templates row claims.
pub(in crate::mcp) fn claims(request: &Request<Body>) -> bool {
    let path = request_path::of(request);
    CLAIMS
        .iter()
        .any(|claim| claim.kind == Kind::Any && claim.matches(request.method(), &path, false))
}

/// Whether the native answer owns `request`: a `GET` on the path from a caller no cookie
/// confines, with the answer bound.
fn bound(state: &FrontDoorState, request: &Request<Body>) -> bool {
    request.method() == Method::GET
        && request_path::of(request) == TEMPLATES_PATH
        && !confined_lists::is_confined(request)
        && state.context.extension::<NativeTemplateList>().is_some()
}

/// The fixed refusal of a bound `GET` marked as an upgrade, or `None` to pass it on.
pub(in crate::mcp) fn refused_upgrade(
    state: &FrontDoorState,
    request: &Request<Body>,
) -> Option<Response<Body>> {
    bound(state, request).then(|| {
        json_response(
            StatusCode::BAD_REQUEST,
            json!({"status": "error", "message": "Upgrade not supported"}),
            false,
        )
    })
}

/// Answers one claimed request, or relays it whole.
pub(in crate::mcp) async fn serve(
    state: &FrontDoorState,
    request: Request<Body>,
) -> Response<Body> {
    if !bound(state, &request) {
        return proxy::forward(state, request).await;
    }
    match state.context.serve_pool() {
        Some(pool) => answer(&pool, request.uri().query(), request.headers()).await,
        None => hub_unavailable(),
    }
}

/// The project a request names before any lookup, following Python's precedence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Requested {
    /// A project taken as given: the global scope, or the caller's header.
    Given(Uuid),
    /// An explicit `project_id`, which must exist.
    Explicit(Uuid),
    /// No project can be named, or `project_id` is no id Postgres reads: Python's 400.
    Unresolved,
    /// A project header Postgres does not read as an id: Python's generic 500.
    Malformed,
}

/// The request's project before any lookup: an explicit global scope, then the caller's
/// header, then the selected-project header, then `project_id`, then a project scope that
/// names none, else the global scope. Query values are the last of a repeated key.
fn requested(query: Option<&str>, headers: &HeaderMap) -> Requested {
    let (mut scope, mut project_id) = (None, None);
    for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        match &*key {
            "scope" => scope = Some(value),
            "project_id" => project_id = Some(value),
            _ => {}
        }
    }
    let scope = scope.as_deref().map(py_strip);
    if scope == Some("global") {
        return Requested::Given(GLOBAL);
    }
    if let Some(header) = project_header(headers) {
        return postgres_uuid(&header).map_or(Requested::Malformed, Requested::Given);
    }
    match project_id.as_deref().map(py_strip) {
        Some(id) if !id.is_empty() => {
            postgres_uuid(id).map_or(Requested::Unresolved, Requested::Explicit)
        }
        _ if scope == Some("project") => Requested::Unresolved,
        _ => Requested::Given(GLOBAL),
    }
}

/// The first project header that is not blank, stripped, read as Starlette reads it (each
/// byte one Latin-1 character).
pub(in crate::mcp) fn project_header(headers: &HeaderMap) -> Option<String> {
    ["x-gobby-caller-project-id", "x-gobby-project-id"]
        .into_iter()
        .filter_map(|name| headers.get(name))
        .map(|value| {
            value
                .as_bytes()
                .iter()
                .copied()
                .map(char::from)
                .collect::<String>()
        })
        .map(|value| py_strip(&value).to_owned())
        .find(|value| !value.is_empty())
}

/// `value` read as Postgres `uuid_in` reads it: 32 hex digits in any case, a hyphen allowed
/// after any group of four but the last, the whole optionally in braces.
fn postgres_uuid(value: &str) -> Option<Uuid> {
    let inner = match value.strip_prefix('{') {
        Some(rest) => rest.strip_suffix('}')?,
        None => value,
    };
    let mut rest = inner;
    let mut digits = String::with_capacity(32);
    for group in 0..8 {
        let (quad, tail) = rest.split_at_checked(4)?;
        if !quad.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        digits.push_str(quad);
        rest = match tail.strip_prefix('-') {
            Some(after) if group < 7 => after,
            _ => tail,
        };
    }
    if !rest.is_empty() {
        return None;
    }
    Uuid::try_parse(&digits).ok()
}

/// The native answer to a bound request. It never relays.
async fn answer(pool: &Pool, query: Option<&str>, headers: &HeaderMap) -> Response<Body> {
    let project = match requested(query, headers) {
        Requested::Given(project) => project,
        Requested::Explicit(project) if exists(pool, project).await => project,
        Requested::Explicit(_) | Requested::Unresolved => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"detail": {
                    "success": false,
                    "error": "project_scope_unresolved",
                    "error_code": "project_scope_unresolved",
                }}),
                false,
            );
        }
        Requested::Malformed => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"status": "error", "message": "Internal server error", "error_logged": true}),
                false,
            );
        }
    };
    match list(pool, project).await {
        Some(templates) => json_response(
            StatusCode::OK,
            json!({"success": true, "templates": templates}),
            false,
        ),
        None => hub_unavailable(),
    }
}

/// Python's answer when the hub is out of reach.
fn hub_unavailable() -> Response<Body> {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"status": "error", "message": "Hub temporarily unavailable"}),
        false,
    )
}

/// The project a request names as `value`, when it exists.
pub(in crate::mcp) async fn existing_project(pool: &Pool, value: &str) -> Option<Uuid> {
    let project = postgres_uuid(value)?;
    exists(pool, project).await.then_some(project)
}

/// Whether `project` exists. Like Python's check, a failed lookup counts as absent.
async fn exists(pool: &Pool, project: Uuid) -> bool {
    if project == GLOBAL {
        return true;
    }
    let Ok(connection) = pool.get().await else {
        return false;
    };
    connection
        .query_opt("SELECT 1 FROM projects WHERE id = $1", &[&project])
        .await
        .is_ok_and(|row| row.is_some())
}

/// The listing for `project`: its rows shadow same-named global rows, in code point order.
/// `None` when the hub fails it.
pub(super) async fn list(pool: &Pool, project: Uuid) -> Option<Vec<Value>> {
    let connection = pool.get().await.ok()?;
    let rows = connection
        .query(
            "SELECT name, owner, project_id = $2::text::uuid AS global, definition
             FROM (
                 SELECT DISTINCT ON (name) name, owner, project_id, definition
                 FROM mcp_server_templates WHERE project_id IN ($1, $2::text::uuid)
                 ORDER BY name, (project_id = $1) DESC
             ) AS effective
             ORDER BY name COLLATE \"C\"",
            &[&project, &GLOBAL_PROJECT_ID],
        )
        .await
        .ok()?;
    rows.into_iter()
        .map(|row| {
            Some(entry(
                row.try_get("name").ok()?,
                row.try_get("owner").ok()?,
                row.try_get("global").ok()?,
                row.try_get("definition").ok()?,
            ))
        })
        .collect()
}

/// One listed template: the row's name, owner and scope, and its definition's public
/// metadata.
fn entry(name: String, owner: String, global: bool, definition: Value) -> Value {
    let fields = fields(definition);
    let params: Vec<Value> = match fields.get("params") {
        Some(Value::Array(params)) => params.iter().filter_map(param).collect(),
        _ => Vec::new(),
    };
    json!({
        "name": name,
        "description": text(&fields, "description").unwrap_or_default(),
        "owner": owner,
        "scope": if global { "global" } else { "project" },
        "params": params,
    })
}

/// A definition's fields as Python's storage reads them: an object as stored, or the object a
/// string encodes. Anything else has none.
fn fields(definition: Value) -> Map<String, Value> {
    match definition {
        Value::Object(fields) => fields,
        Value::String(text) => match serde_json::from_str(&text) {
            Ok(Value::Object(fields)) => fields,
            _ => Map::new(),
        },
        _ => Map::new(),
    }
}

/// A parameter's seven public fields, each typed or its default; `None` for an entry that
/// is no object or has no string name.
fn param(value: &Value) -> Option<Value> {
    let fields = value.as_object()?;
    let name = text(fields, "name")?;
    let flag = |key| fields.get(key).and_then(Value::as_bool).unwrap_or(false);
    let choices = match fields.get("choices") {
        Some(Value::Array(choices)) if choices.iter().all(Value::is_string) => choices.clone(),
        _ => Vec::new(),
    };
    Some(json!({
        "name": name,
        "required": flag("required"),
        "secret": flag("secret"),
        "env": text(fields, "env"),
        "arg_flag": text(fields, "arg_flag"),
        "choices": choices,
        "description": text(fields, "description").unwrap_or_default(),
    }))
}

/// A field's value when it is a string.
fn text<'a>(fields: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    fields.get(key).and_then(Value::as_str)
}

#[cfg(test)]
#[path = "template_list/tests.rs"]
mod tests;
