//! The native Sessions lookup routes, ported from Python's
//! `routes/sessions/lifecycle.py` `find_current` and `find_by_terminal_context`.
//!
//! Admission is decided before the body is read or the pool is touched. A
//! confined browser session is held to its verified project: a body naming
//! another project is refused before any hub access, and an absent one takes the
//! verified project, so a confined caller never resolves a project from `cwd`.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, Response, StatusCode};
use axum::routing::{get, post};
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::lookup::{LookupError, find_by_terminal_context, find_current};
use crate::model::{McpSession, SessionRow, TaskRefs};

use crate::family::SessionsHost;

mod control;
mod dirty_paths;
pub(crate) mod mutations;
mod session_artifacts;
mod terminal_binding;
mod transcript_bodies;
mod transcripts;
mod variables;

/// The routes the family serves.
pub(crate) fn router<S: SessionsHost>() -> Router<S> {
    mutations::router()
        .merge(variables::router())
        .merge(dirty_paths::router())
        .merge(terminal_binding::router())
        .merge(session_artifacts::router())
        .route(
            "/api/sessions/{session_id}/messages",
            get(crate::messages::rendered::<S>),
        )
        .merge(transcripts::router())
}

/// Whether the family answers this request itself.
pub(crate) fn claims(parts: &axum::http::request::Parts) -> bool {
    mutations::claims(parts)
        || variables::claims(parts)
        || dirty_paths::claims(parts)
        || terminal_binding::claims(parts)
        || transcripts::claims(parts)
        || crate::messages::claims(parts)
}

const FIND_CURRENT: &str = "/api/sessions/find_current";
const FIND_BY_TERMINAL_CONTEXT: &str = "/api/sessions/find_by_terminal_context";

/// The two lookup routes over the shared serve pool.
pub fn lookup_router(pool: Arc<Pool>) -> Router {
    let current = Arc::clone(&pool);
    Router::new()
        .route(
            FIND_CURRENT,
            post(move |request: Request| current_route(Arc::clone(&current), request)),
        )
        .route(
            FIND_BY_TERMINAL_CONTEXT,
            post(move |request: Request| terminal_route(Arc::clone(&pool), request)),
        )
}

/// The project a confined caller is held to, `None` for an unconfined one.
type Confined = Option<String>;

/// The caller classes these routes admit, as the recorded matrix answers them.
fn admit(admission: &Admission) -> Result<Confined, Refusal> {
    let refused = |code| Err(Refusal::new(StatusCode::UNAUTHORIZED, Some(code)));
    match admission {
        Admission::Rejected(refusal) => Err(refusal.clone()),
        Admission::Unauthenticated => refused("missing_auth"),
        Admission::Admitted(caller) => match caller {
            Caller::ApiKey { .. } | Caller::Browser { .. } | Caller::BreakGlass => Ok(None),
            Caller::BrowserConfined(confinement) => Ok(Some(confinement.project_id.clone())),
            // A renewal bearer and a runtime grant are admitted only on the runtime handshake
            // and the grant routes.
            Caller::Agent(_)
            | Caller::AgentRenewal(_)
            | Caller::RuntimeGrant(_)
            | Caller::Internal { .. }
            | Caller::DaemonOwned { .. } => refused("route_not_permitted"),
        },
    }
}

/// FastAPI's `HTTPException` body.
fn detail(status: StatusCode, message: &str) -> Response<Body> {
    json_response(status, &json!({ "detail": message }))
}

fn internal_error() -> Response<Body> {
    detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

fn json_response(status: StatusCode, body: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// `{"session": to_dict}`; the HTTP routes hydrate no task refs, so each is null.
fn session_reply(row: Option<SessionRow>) -> Response<Body> {
    let session = row.map(|row| {
        let refs = TaskRefs {
            claimed_task_refs: Some(None),
            created_task_refs: Some(None),
            closed_task_refs: Some(None),
        };
        McpSession::from_row(&row, refs)
    });
    match serde_json::to_value(session) {
        Ok(session) => json_response(StatusCode::OK, &json!({ "session": session })),
        Err(_) => internal_error(),
    }
}

/// Python truthiness of a JSON value.
pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
    }
}

/// Admission, then the JSON object body. A non-object or malformed body is
/// Python's `body.get` failing inside the route's catch-all: a 500. A confined
/// caller's project is checked against the body before any hub access.
async fn admitted_body(
    request: Request,
) -> Result<(Map<String, Value>, Confined), Box<Response<Body>>> {
    let (parts, body) = request.into_parts();
    let confined = admit(admission::of(&parts)).map_err(Refusal::into_response)?;
    let bytes = to_bytes(body, usize::MAX)
        .await
        .map_err(|_| internal_error())?;
    let parsed = admission::json_text(&bytes).and_then(|text| serde_json::from_str(&text).ok());
    let Some(Value::Object(mut body)) = parsed else {
        return Err(Box::new(internal_error()));
    };
    if let Some(project) = &confined {
        if truthy(body.get("project_id")) {
            if body.get("project_id").and_then(Value::as_str) != Some(project.as_str()) {
                return Err(Box::new(
                    Refusal::new(StatusCode::FORBIDDEN, Some("browser_authority_refused"))
                        .into_response(),
                ));
            }
        } else {
            body.insert("project_id".into(), Value::String(project.clone()));
        }
    }
    Ok((body, confined))
}

async fn current_route(pool: Arc<Pool>, request: Request) -> Response<Body> {
    let (body, confined) = match admitted_body(request).await {
        Ok(admitted) => admitted,
        Err(response) => return *response,
    };
    if !truthy(body.get("external_id")) || !truthy(body.get("source")) {
        return detail(
            StatusCode::BAD_REQUEST,
            "Required fields: external_id, source",
        );
    }
    let mut project = body.get("project_id").cloned();
    if !truthy(project.as_ref()) && confined.is_none() && truthy(body.get("cwd")) {
        // Python's `resolve_project_id`: any failure is the route's 500.
        let Some(cwd) = body.get("cwd").and_then(Value::as_str).map(PathBuf::from) else {
            return internal_error();
        };
        match tokio::task::spawn_blocking(move || project_from_cwd(&cwd)).await {
            Ok(Some(id)) => project = Some(Value::String(id)),
            _ => return internal_error(),
        }
    }
    if !truthy(project.as_ref()) {
        return detail(
            StatusCode::BAD_REQUEST,
            "Required: project_id or cwd (to resolve project)",
        );
    }
    // A value the hub cannot compare as text or a uuid fails the statement in Python.
    let (Some(external_id), Some(source), Some(project_id)) = (
        body.get("external_id").and_then(Value::as_str),
        body.get("source").and_then(Value::as_str),
        project
            .as_ref()
            .and_then(Value::as_str)
            .and_then(|id| Uuid::try_parse(id).ok()),
    ) else {
        return internal_error();
    };
    let found = pool
        .transaction(None, async |tx| {
            find_current(tx, external_id, project_id, source).await
        })
        .await;
    match found {
        Ok(row) => session_reply(row),
        Err(_) => internal_error(),
    }
}

async fn terminal_route(pool: Arc<Pool>, request: Request) -> Response<Body> {
    let (body, _) = match admitted_body(request).await {
        Ok(admitted) => admitted,
        Err(response) => return *response,
    };
    if !truthy(body.get("project_id")) {
        return detail(StatusCode::BAD_REQUEST, "Required field: project_id");
    }
    let parent_pid = match body.get("parent_pid") {
        None | Some(Value::Null) => {
            return detail(StatusCode::BAD_REQUEST, "Required field: parent_pid");
        }
        Some(pid) => pid,
    };
    if !matches!(parent_pid, Value::Number(n) if n.as_u64().is_some_and(|pid| pid > 0)) {
        return detail(
            StatusCode::BAD_REQUEST,
            "parent_pid must be a positive integer",
        );
    }
    // Python strips the project and answers no session for a non-string or blank one.
    let project = body
        .get("project_id")
        .and_then(Value::as_str)
        .map(admission::py_strip)
        .filter(|project| !project.is_empty());
    let Some(project) = project else {
        return session_reply(None);
    };
    let Ok(project_id) = Uuid::try_parse(project) else {
        return internal_error();
    };
    let context = body.get("terminal_context").and_then(Value::as_object);
    let found = pool
        .transaction(None, async |tx| {
            find_by_terminal_context(tx, project_id, parent_pid, context).await
        })
        .await;
    match found {
        Ok(row) => session_reply(row),
        Err(LookupError::InvalidParentPid) => detail(
            StatusCode::BAD_REQUEST,
            "parent_pid must be a positive integer",
        ),
        Err(_) => internal_error(),
    }
}

/// Python's `get_project_context(cwd)`: the nearest `.gobby/project.json` from the
/// resolved `cwd` upward, whose `id` names the project. Only the project file is
/// read. A non-string `id` is `None`: Python's `str(id)` is never a uuid the
/// lookup can compare, so both fail the route.
fn project_from_cwd(cwd: &Path) -> Option<String> {
    let resolved = resolve_path(cwd)?;
    let root = resolved
        .ancestors()
        .find(|dir| dir.join(".gobby").join("project.json").exists())?;
    let text = std::fs::read(root.join(".gobby").join("project.json")).ok()?;
    let value: Value = serde_json::from_slice(&text).ok()?;
    value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// `Path.resolve()` without `strict`: absolute, with the longest existing prefix
/// canonicalized and any missing tail kept. A link whose target is missing is followed, and
/// a `..` in the tail is applied. None for a loop of links, and for a path that needs more
/// than 40 rounds.
pub(crate) fn resolve_path(path: &Path) -> Option<PathBuf> {
    let mut next = std::path::absolute(path).ok()?;
    // As many links as the platforms follow before they report a loop.
    for _ in 0..40 {
        // Without a trailing slash, which would make `read_link` follow the link itself.
        let absolute: PathBuf = next.components().collect();
        let mut existing = absolute.as_path();
        next = loop {
            if let Ok(mut resolved) = existing.canonicalize() {
                let tail = absolute.strip_prefix(existing).ok()?;
                if !tail.components().any(|part| part == Component::ParentDir) {
                    // Joining an empty tail would add a trailing slash.
                    resolved.extend(tail);
                    return Some(resolved);
                }
                for part in tail.components() {
                    if part == Component::ParentDir {
                        resolved.pop();
                    } else {
                        resolved.push(part);
                    }
                }
                // What follows the `..` may exist, so it is resolved again.
                break resolved;
            }
            if let Ok(target) = existing.read_link() {
                let tail = absolute.strip_prefix(existing).ok()?;
                break existing.parent()?.join(target).join(tail);
            }
            existing = existing.parent()?;
        };
    }
    None
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::resolve_path;

    #[test]
    fn resolve_path_follows_dangling_links_and_stops_at_a_loop() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).expect("create the directory");
        let root = dir.canonicalize().expect("canonical directory");
        for (target, link) in [
            ("second", "first"),
            ("third", "second"),
            ("missing", "third"),
            ("loop-b", "loop-a"),
            ("loop-a", "loop-b"),
            ("inside/next", "inside"),
        ] {
            symlink(target, root.join(link)).expect("create a link");
        }
        let resolved = ["", "first", "first/", "first/tail", "loop-a", "inside"]
            .map(|name| resolve_path(&root.join(name)));
        std::fs::remove_dir_all(&root).expect("remove the directory");
        // Compared as text, because path equality ignores a trailing slash.
        let resolved = resolved.map(|path| path.map(|path| path.display().to_string()));
        let expected = |name: &str| Some(format!("{}{name}", root.display()));
        assert_eq!(
            resolved,
            [
                expected(""),
                expected("/missing"),
                expected("/missing"),
                expected("/missing/tail"),
                None,
                None,
            ]
        );
    }
}
