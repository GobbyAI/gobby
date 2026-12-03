//! The native Sessions write routes, ported from Python's `routes/sessions/core.py`
//! `register` and `routes/sessions/lifecycle.py`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Response, StatusCode};
use axum::routing::{any, post};
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    admit, admitted_body, detail, internal_error, json_response, project_from_cwd, session_reply,
    truthy,
};
use crate::events::StatusEffects;
use crate::family::{SessionServices, SessionsHost};
use crate::mutate::{bulk_move_sessions, update_status_in};
use crate::ports::UnboundTerminals;
use crate::refs::{SessionReference, python_uuid, resolve_session_ref};
use crate::register::{
    MissingTranscript, RegisterError, Registration, register_in, revive_registered,
};
use crate::terminal_kill;

const PREFIX: &str = "/api/sessions/";
const GIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Routes served here only to refuse a caller. Their other requests stay Python's until
/// each route is ported.
const REFUSALS: [&str; 5] = [
    "release-composer",
    "variables/get",
    "variables/set",
    "dirty-path-approvals",
    "native-terminal-binding",
];

pub(super) fn router<S: SessionsHost>() -> Router<S> {
    let mut router = Router::new()
        .route("/api/sessions/register", post(register::<S>))
        .route("/api/sessions/update_status", post(update_status::<S>))
        .route("/api/sessions/bulk-move", post(bulk_move::<S>))
        .route("/api/sessions/statusline", post(retired_statusline))
        .route("/api/sessions/{session_id}/expire", post(expire::<S>))
        .route("/api/sessions/{session_id}/stop", any(refuse));
    for suffix in REFUSALS {
        router = router.route(&format!("{PREFIX}{{session_id}}/{suffix}"), post(refuse));
    }
    router
}

pub(super) fn claims(parts: &Parts) -> bool {
    let Some(rest) = parts.uri.path().strip_prefix(PREFIX) else {
        return false;
    };
    if parts.method == Method::POST
        && matches!(
            rest,
            "register" | "update_status" | "bulk-move" | "statusline"
        )
    {
        return true;
    }
    let Some((_, action)) = rest.split_once('/') else {
        return false;
    };
    match action {
        "expire" => parts.method == Method::POST,
        "stop" => {
            [Method::POST, Method::GET, Method::DELETE].contains(&parts.method)
                && refusal(admission::of(parts), action).is_some()
        }
        _ => {
            parts.method == Method::POST
                && REFUSALS.contains(&action)
                && refusal(admission::of(parts), action).is_some()
        }
    }
}

/// The refusal a route not served here yet gives this caller, if any.
fn refusal(admission: &Admission, action: &str) -> Option<Response<Body>> {
    // Agents reach the variables of their own session only. Python decides which session a
    // reference names.
    if matches!(admission, Admission::Admitted(Caller::Agent(_)))
        && action.starts_with("variables/")
    {
        return None;
    }
    // Python admits a confined browser to reads only, through its own route list.
    if matches!(admission, Admission::Admitted(Caller::BrowserConfined(_))) {
        return None;
    }
    admit(admission).err().map(Refusal::into_response)
}

async fn refuse(request: Request) -> Response<Body> {
    let (parts, _) = request.into_parts();
    parts
        .uri
        .path()
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.split_once('/'))
        .and_then(|(_, action)| refusal(admission::of(&parts), action))
        // `claims` admits only refused requests to this handler.
        .unwrap_or_else(internal_error)
}

async fn retired_statusline(request: Request) -> Response<Body> {
    let (parts, _) = request.into_parts();
    match admit(admission::of(&parts)) {
        Ok(_) => detail(StatusCode::NOT_FOUND, "Not Found"),
        Err(refusal) => refusal.into_response(),
    }
}

fn unavailable() -> Response<Body> {
    detail(
        StatusCode::SERVICE_UNAVAILABLE,
        "Session manager not available",
    )
}

/// The status Python's route gives a typed failure. Anything else is its catch-all 500,
/// which names no cause.
fn domain_response(error: &DomainError) -> Response<Body> {
    match error.class() {
        DomainErrorClass::Missing => detail(StatusCode::NOT_FOUND, error.message()),
        DomainErrorClass::Unavailable => detail(StatusCode::SERVICE_UNAVAILABLE, error.message()),
        _ => internal_error(),
    }
}

async fn update_status<S: SessionsHost>(State(host): State<S>, request: Request) -> Response<Body> {
    let body = match admitted_body(request).await {
        Ok((body, _)) => body,
        Err(response) => return response,
    };
    let Some(services) = host.session_services() else {
        return unavailable();
    };
    if !truthy(body.get("session_id")) || !truthy(body.get("status")) {
        return detail(
            StatusCode::BAD_REQUEST,
            "Required fields: session_id, status",
        );
    }
    let (Some(id), Some(status)) = (
        body.get("session_id")
            .and_then(Value::as_str)
            .and_then(python_uuid),
        body.get("status").and_then(Value::as_str),
    ) else {
        return internal_error();
    };
    let updated = services
        .pool()
        .transaction(None, async |tx| -> Result<_, WriteError> {
            Ok(update_status_in(tx, id, status, None, services.sink()).await?)
        })
        .await;
    match updated {
        Ok(Some(row)) => session_reply(Some(row)),
        Ok(None) => detail(StatusCode::NOT_FOUND, "Session not found"),
        Err(_) => internal_error(),
    }
}

/// Either failure is the route's 500, so neither keeps its cause.
struct WriteError;

impl From<DomainError> for WriteError {
    fn from(_: DomainError) -> Self {
        Self
    }
}

impl From<TransactionError> for WriteError {
    fn from(_: TransactionError) -> Self {
        Self
    }
}

async fn bulk_move<S: SessionsHost>(State(host): State<S>, request: Request) -> Response<Body> {
    let body = match admitted_body(request).await {
        Ok((body, _)) => body,
        Err(response) => return response,
    };
    let Some(services) = host.session_services() else {
        return unavailable();
    };
    if !truthy(body.get("session_ids")) || !truthy(body.get("target_project_id")) {
        return detail(
            StatusCode::BAD_REQUEST,
            "Required: session_ids (list) and target_project_id",
        );
    }
    let (Some(ids), Some(target)) = (
        body.get("session_ids").and_then(Value::as_array),
        body.get("target_project_id")
            .and_then(Value::as_str)
            .and_then(python_uuid),
    ) else {
        return internal_error();
    };
    let ids: Vec<String> = ids
        .iter()
        .map(|id| id.as_str().map_or_else(|| id.to_string(), str::to_owned))
        .collect();
    let known = services
        .pool()
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.query_opt("SELECT 1 FROM projects WHERE id = $1", &[&target])
                .await
        })
        .await;
    match known {
        Ok(Some(_)) => {}
        Ok(None) => return detail(StatusCode::BAD_REQUEST, "Target project not found"),
        Err(_) => return internal_error(),
    }
    match bulk_move_sessions(services.pool(), target, &ids, services.sink()).await {
        Ok(result) => json_response(
            StatusCode::OK,
            &json!({
                "status": "success",
                "moved": result.moved_ids.len(),
                "errors": result.errors,
                "total": ids.len(),
            }),
        ),
        Err(_) => internal_error(),
    }
}

async fn expire<S: SessionsHost>(State(host): State<S>, request: Request) -> Response<Body> {
    let (parts, _) = request.into_parts();
    let admission = admission::of(&parts);
    if let Err(refusal) = admit(admission) {
        return refusal.into_response();
    }
    let Admission::Admitted(caller) = admission else {
        return internal_error();
    };
    let services = host.session_services();
    let Some(services) = services else {
        return unavailable();
    };
    let Some(id) = parts
        .uri
        .path()
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.strip_suffix("/expire"))
        .and_then(python_uuid)
    else {
        return detail(StatusCode::NOT_FOUND, "Session not found");
    };
    let terminals = UnboundTerminals::new(services.pool());
    let expired = terminal_kill::expire_session(
        Some(services.pool()),
        caller,
        id,
        &terminals,
        services.sink(),
    )
    .await;
    match expired {
        Ok(body) => json_response(StatusCode::OK, &body),
        Err(error) => domain_response(&error),
    }
}

async fn register<S: SessionsHost>(State(host): State<S>, request: Request) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let confined = match admit(admission::of(&parts)) {
        Ok(confined) => confined,
        Err(refusal) => return refusal.into_response(),
    };
    let Ok(bytes) = to_bytes(body, usize::MAX).await else {
        return internal_error();
    };
    let body = match register_body_value(&parts.headers, &bytes)
        .and_then(|body| validated_register_body(body).map_err(unprocessable))
    {
        Ok(body) => body,
        Err((status, body)) => return json_response(status, &body),
    };
    if let Some(project) = &confined
        && text(&body, "project_id") != Some(project)
    {
        return Refusal::new(StatusCode::FORBIDDEN, Some("browser_authority_refused"))
            .into_response();
    }
    match host.session_services() {
        Some(services) => register_body(&services, &parts.headers, &body).await,
        None => unavailable(),
    }
}

async fn register_body(
    services: &SessionServices,
    headers: &HeaderMap,
    body: &Map<String, Value>,
) -> Response<Body> {
    let mut branch = text(body, "git_branch").map(str::to_owned);
    if branch.is_none()
        && let Some(path) = text(body, "project_path")
    {
        branch = current_branch(Path::new(path)).await;
    }
    let project = match text(body, "project_id") {
        Some(project) => project.to_owned(),
        None => match project_of_directory(text(body, "cwd")).await {
            Ok(project) => project,
            Err(response) => return response,
        },
    };
    // A value the hub cannot store as a uuid fails the statement in Python.
    let parent = match body.get("parent_session_id").and_then(Value::as_str) {
        Some(parent) => match python_uuid(parent) {
            Some(parent) => Some(parent),
            None => return internal_error(),
        },
        None => None,
    };
    let (Some(project_id), Some(machine_id)) = (
        python_uuid(&project),
        read_machine_id_from_home(services.home())
            .ok()
            .and_then(|machine| python_uuid(&machine)),
    ) else {
        return internal_error();
    };
    let external_id = body
        .get("external_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let registration = Registration {
        external_id,
        source: text(body, "source").unwrap_or("Claude Code"),
        machine_id,
        project_id,
        transcript_path: body.get("transcript_path").and_then(Value::as_str),
        git_branch: branch.as_deref(),
        parent_session_id: parent,
        agent_run_id: None,
        agent_depth: 0,
        sandbox_enabled: body.get("sandbox_enabled").and_then(lax_bool),
        sandbox_policy_hash: None,
    };
    let registered = services
        .pool()
        .transaction(None, async |tx| {
            register_in(tx, &registration, MissingTranscript::Clear).await
        })
        .await;
    let registered = match registered {
        Ok(registered) => registered,
        Err(error) => {
            return match (&error, error.ownership_envelope()) {
                (_, Some(envelope)) => {
                    json_response(StatusCode::CONFLICT, &json!({ "detail": envelope }))
                }
                (RegisterError::MachineNotRegistered(_), None) => {
                    detail(StatusCode::CONFLICT, &error.to_string())
                }
                _ => internal_error(),
            };
        }
    };
    (services.sink())(StatusEffects {
        session_id: registered.row.id,
        project_id: registered.row.project_id,
        event: registered.event,
        transition: None,
    });
    let mut row = registered.row;
    if row.status.as_deref() == Some("expired") {
        // Only the session itself may revive its row: it names itself in the header.
        let caller = headers
            .get("x-gobby-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|caller| !caller.is_empty());
        let revived = async {
            let caller = match caller {
                Some(caller) => resolve(services.pool(), caller, Some(project_id)).await?,
                None => None,
            };
            let terminals = UnboundTerminals::new(services.pool());
            revive_registered(services.pool(), row, caller, &terminals, services.sink()).await
        };
        row = match revived.await {
            Ok(row) => row,
            Err(_) => return internal_error(),
        };
    }
    json_response(
        StatusCode::OK,
        &json!({
            "status": "registered",
            "external_id": external_id,
            "id": row.id,
            "machine_id": machine_id,
            "session_status": row.status,
        }),
    )
}

/// The session a reference names, or none for any reference that does not resolve.
pub(crate) async fn resolve(
    pool: &Pool,
    reference: &str,
    project_id: Option<Uuid>,
) -> Result<Option<Uuid>, TransactionError> {
    let resolved = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            resolve_session_ref(tx, reference, project_id).await
        })
        .await?;
    Ok(match resolved {
        SessionReference::Found(id) => Some(id),
        _ => None,
    })
}

/// A nonempty string field.
fn text<'a>(body: &'a Map<String, Value>, field: &str) -> Option<&'a str> {
    body.get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// The project whose `.gobby/project.json` covers `cwd`, or the daemon's own directory.
async fn project_of_directory(cwd: Option<&str>) -> Result<String, Response<Body>> {
    let directory = match cwd {
        Some(cwd) => PathBuf::from(cwd),
        None => std::env::current_dir().map_err(|_| internal_error())?,
    };
    let lookup = directory.clone();
    match tokio::task::spawn_blocking(move || project_from_cwd(&lookup)).await {
        Ok(Some(project)) => Ok(project),
        Ok(None) => Err(detail(
            StatusCode::BAD_REQUEST,
            &format!(
                "No .gobby/project.json found in {} or parents. \
                 Run 'gobby init' to initialize a project.",
                directory.display()
            ),
        )),
        Err(_) => Err(internal_error()),
    }
}

/// The checked-out branch, or none when git cannot name one in time.
async fn current_branch(directory: &Path) -> Option<String> {
    let mut git = tokio::process::Command::new("git");
    // `-C` instead of a child working directory, which can fork the whole daemon.
    git.arg("-C")
        .arg(directory)
        .args(["branch", "--show-current"])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(GIT_TIMEOUT, git.output())
        .await
        .ok()?
        .ok()?;
    let branch = String::from_utf8(output.stdout).ok()?;
    Some(branch.trim().to_owned()).filter(|branch| output.status.success() && !branch.is_empty())
}

/// FastAPI's answer to a request its models refuse.
fn unprocessable(errors: Vec<Value>) -> (StatusCode, Value) {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({ "detail": errors }),
    )
}

/// The value FastAPI hands to the model: the decoded JSON, the text itself when the content
/// type is not JSON, or null for an empty body.
fn register_body_value(headers: &HeaderMap, bytes: &[u8]) -> Result<Value, (StatusCode, Value)> {
    if bytes.is_empty() {
        return Ok(Value::Null);
    }
    if !headers
        .get(CONTENT_TYPE)
        .is_some_and(|value| admission::json_media_type(value.as_bytes()))
    {
        // Python cannot encode its own refusal of a body that is not UTF-8, so its
        // application-wide handler answers.
        return String::from_utf8(bytes.to_vec())
            .map(Value::String)
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({
                        "status": "error",
                        "message": "Internal server error",
                        "error_logged": true,
                    }),
                )
            });
    }
    let text = admission::json_text(bytes).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            json!({"detail": "There was an error parsing the body"}),
        )
    })?;
    serde_json::from_str(&text).map_err(|refused| {
        // Python reads a few texts that serde_json cannot hold, such as a lone surrogate. They
        // have no Python error, so serde_json's own is reported.
        let (position, message) = admission::json_decode_error(&text).map_or_else(
            || (0, refused.to_string()),
            |(position, message)| (position, message.to_owned()),
        );
        unprocessable(vec![json!({
            "type": "json_invalid",
            "loc": ["body", position],
            "msg": "JSON decode error",
            "input": {},
            "ctx": {"error": message},
        })])
    })
}

/// The body as Python's `SessionRegisterRequest`, or FastAPI's list of errors.
fn validated_register_body(body: Value) -> Result<Map<String, Value>, Vec<Value>> {
    let error = |kind: &str, loc: Value, message: &str, input: &Value| json!({"type": kind, "loc": loc, "msg": message, "input": input});
    let body = match body {
        Value::Object(body) => body,
        Value::Null => {
            let loc = json!(["body"]);
            return Err(vec![error("missing", loc, "Field required", &Value::Null)]);
        }
        other => {
            return Err(vec![error(
                "model_attributes_type",
                json!(["body"]),
                "Input should be a valid dictionary or object to extract fields from",
                &other,
            )]);
        }
    };
    let mut errors = Vec::new();
    for field in [
        "external_id",
        "transcript_path",
        "source",
        "parent_session_id",
        "status",
        "project_id",
        "project_path",
        "git_branch",
        "cwd",
    ] {
        let loc = json!(["body", field]);
        match body.get(field) {
            None if field == "external_id" => {
                let input = Value::Object(body.clone());
                errors.push(error("missing", loc, "Field required", &input));
            }
            None | Some(Value::String(_)) => {}
            Some(Value::Null) if field != "external_id" => {}
            Some(other) => {
                errors.push(error(
                    "string_type",
                    loc,
                    "Input should be a valid string",
                    other,
                ));
            }
        }
    }
    if let Some(value) = body.get("sandbox_enabled").filter(|value| !value.is_null())
        && lax_bool(value).is_none()
    {
        let (kind, message) = match value {
            Value::String(_) | Value::Number(_) => (
                "bool_parsing",
                "Input should be a valid boolean, unable to interpret input",
            ),
            _ => ("bool_type", "Input should be a valid boolean"),
        };
        errors.push(error(
            kind,
            json!(["body", "sandbox_enabled"]),
            message,
            value,
        ));
    }
    if errors.is_empty() {
        Ok(body)
    } else {
        Err(errors)
    }
}

/// Pydantic's lax boolean.
fn lax_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => match number.as_f64() {
            Some(1.0) => Some(true),
            Some(0.0) => Some(false),
            _ => None,
        },
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}
