//! The native Sessions lookup and read routes, ported from Python's
//! `routes/sessions/{core,lifecycle,changes}.py`.
//!
//! Admission is decided before the body is read or the pool is touched. A
//! confined browser session is held to its verified project: a request naming
//! another project is refused before any hub access, and an absent one takes the
//! verified project, so a confined caller never resolves a project from `cwd`.

use std::convert::Infallible;
use std::fmt::Display;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{FromRequestParts, Path as UrlPath, Request};
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, Response, StatusCode};
use axum::routing::{get, post};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::domain_error::{self, DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::browser;
use crate::detail::{confine_parent, py_int, session_detail};
use crate::git_views::{
    CheckoutRead, CheckoutSession, Workspace, changed_files, file_diff, resolve_changes_workspace,
};
use crate::list::{HttpListFilters, SessionCursor, list_http_sessions};
use crate::lookup::{LookupError, find_by_terminal_context, find_current};
use crate::model::{McpSession, SessionRow, TaskRefs};
use crate::owner::{CommitCountRead, ContextOverridesRead, DetailOwners, ListOwners, internal};
use crate::ports::{
    AgentsRead, MemoryRead, PipelinesRead, ProjectScope, SessionVariablesRead, SkillsRead,
    TaskRead, VariableDefaultsRead, WebChatRead,
};
use crate::store::session_row;
use crate::usage::usage_breakdown;

use crate::family::SessionsHost;

mod control;
mod dirty_paths;
mod generate_summary;
pub(crate) mod mutations;
mod operator_delete;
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
        .merge(operator_delete::router())
        .merge(terminal_binding::router())
        .merge(session_artifacts::router())
        .merge(generate_summary::router())
        .route(
            "/api/sessions/{session_id}/messages",
            get(crate::messages::rendered::<S>),
        )
        .merge(transcripts::router())
        .merge(lookup_routes())
        .merge(object_routes())
}

/// Whether the family answers this request itself.
pub(crate) fn claims(parts: &Parts) -> bool {
    let (method, path) = (&parts.method, parts.uri.path());
    mutations::claims(parts)
        || variables::claims(parts)
        || dirty_paths::claims(parts)
        || operator_delete::claims(parts)
        || terminal_binding::claims(parts)
        || transcripts::claims(parts)
        || session_artifacts::claims(parts)
        || generate_summary::claims(parts)
        || crate::messages::claims(parts)
        || (method == Method::POST && [FIND_CURRENT, FIND_BY_TERMINAL_CONTEXT].contains(&path))
        || browser::usage_read(method, path)
        || browser::object_read(method, path)
}

const FIND_CURRENT: &str = "/api/sessions/find_current";
const FIND_BY_TERMINAL_CONTEXT: &str = "/api/sessions/find_by_terminal_context";

/// The two lookup routes over the shared serve pool.
pub fn lookup_router(pool: Arc<Pool>) -> Router {
    lookup_routes().with_state(pool)
}

fn lookup_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    LookupPool: FromRequestParts<S>,
{
    Router::new()
        .route(FIND_CURRENT, post(current_route))
        .route(FIND_BY_TERMINAL_CONTEXT, post(terminal_route))
}

/// The pool the lookup routes read, given directly or taken from the daemon's services.
struct LookupPool(Arc<Pool>);

impl FromRequestParts<Arc<Pool>> for LookupPool {
    type Rejection = Infallible;

    async fn from_request_parts(_: &mut Parts, pool: &Arc<Pool>) -> Result<Self, Infallible> {
        Ok(Self(Arc::clone(pool)))
    }
}

impl<S: SessionsHost> FromRequestParts<S> for LookupPool {
    type Rejection = Response<Body>;

    async fn from_request_parts(parts: &mut Parts, host: &S) -> Result<Self, Response<Body>> {
        match host.session_services() {
            Some(services) => Ok(Self(services.pool_handle())),
            None => Err(unserved(parts)),
        }
    }
}

/// The reply of a route whose services are missing: the caller's refusal, if any, comes
/// before the 503.
fn unserved(parts: &Parts) -> Response<Body> {
    match admit(admission::of(parts)) {
        Ok(_) => mutations::unavailable(),
        Err(refusal) => refusal.into_response(),
    }
}

/// What the read routes serve from: the shared pool, this daemon's machine and the
/// owners of everything outside the Sessions store.
pub struct ReadServices {
    pub pool: Arc<Pool>,
    pub serving_machine: Uuid,
    pub agents: Arc<dyn AgentsRead>,
    pub tasks: Arc<dyn TaskRead>,
    pub pipelines: Arc<dyn PipelinesRead>,
    pub web_chat: Arc<dyn WebChatRead>,
    pub memory: Arc<dyn MemoryRead>,
    pub skills: Arc<dyn SkillsRead>,
    pub variable_defaults: Arc<dyn VariableDefaultsRead>,
    pub variables: Arc<dyn SessionVariablesRead>,
    pub commits: Arc<dyn CommitCountRead>,
    pub checkouts: Arc<dyn CheckoutRead>,
    pub overrides: Arc<dyn ContextOverridesRead>,
}

/// The list, usage, detail, changes and diff routes. The family mounts all but the list.
pub fn read_router(reads: Arc<ReadServices>) -> Router {
    object_routes()
        .route("/api/sessions", get(list_route))
        .with_state(reads)
}

fn object_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    Reads: FromRequestParts<S>,
{
    Router::new()
        .route(browser::USAGE, get(usage_route))
        .route("/api/sessions/{session_id}", get(detail_route))
        .route("/api/sessions/{session_id}/changes", get(changes_route))
        .route("/api/sessions/{session_id}/changes/diff", get(diff_route))
}

/// The read services, given directly or taken from the daemon's services.
struct Reads(Arc<ReadServices>);

impl FromRequestParts<Arc<ReadServices>> for Reads {
    type Rejection = Infallible;

    async fn from_request_parts(
        _: &mut Parts,
        reads: &Arc<ReadServices>,
    ) -> Result<Self, Infallible> {
        Ok(Self(Arc::clone(reads)))
    }
}

impl<S: SessionsHost> FromRequestParts<S> for Reads {
    type Rejection = Response<Body>;

    async fn from_request_parts(parts: &mut Parts, host: &S) -> Result<Self, Response<Body>> {
        match host
            .session_services()
            .and_then(|services| services.reads())
        {
            Some(reads) => Ok(Self(reads)),
            None => Err(unserved(parts)),
        }
    }
}

/// The reply of a read that stops early, boxed to keep the `Ok` path small.
type Stopped = Box<Response<Body>>;

/// A read's admitted scope and its query. A confined caller naming any other project is
/// refused here, before validation and before any hub, file or Git access.
fn admitted_query(request: &Request) -> Result<(ProjectScope, Query), Stopped> {
    let admission = request.extensions().get::<Admission>().ok_or_else(|| {
        let code = Some(admission::ADMISSION_UNAVAILABLE);
        Refusal::new(StatusCode::SERVICE_UNAVAILABLE, code).into_response()
    })?;
    let confined = admit(admission).map_err(Refusal::into_response)?;
    let query = Query {
        pairs: admission::query_pairs(request.uri().query().unwrap_or_default()),
        errors: Vec::new(),
    };
    let Some(project) = confined else {
        return Ok((ProjectScope::Unconfined, query));
    };
    let foreign = query.pairs.iter().any(|(name, value)| {
        matches!(name.as_str(), "project_id" | "projectId") && *value != project
    });
    match Uuid::try_parse(&project) {
        Ok(id) if !foreign => Ok((ProjectScope::Confined(id), query)),
        _ => {
            let code = Some("browser_authority_refused");
            Err(Refusal::new(StatusCode::FORBIDDEN, code)
                .into_response()
                .into())
        }
    }
}

/// A query string read as FastAPI reads it: the last value of a repeated key, and every
/// failed parameter in one 422.
struct Query {
    pairs: Vec<(String, String)>,
    errors: Vec<Value>,
}

impl Query {
    fn last(&self, name: &str) -> Option<&str> {
        let mut pairs = self.pairs.iter().rev();
        pairs
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// A text filter. Python reads an empty one as no filter.
    fn text(&self, name: &str) -> Option<String> {
        let value = self.last(name).filter(|value| !value.is_empty());
        value.map(str::to_owned)
    }

    fn all(&self, name: &str) -> Vec<String> {
        let named = self.pairs.iter().filter(|(key, _)| key == name);
        named.map(|(_, value)| value.clone()).collect()
    }

    fn invalid(&mut self, kind: &str, name: &str, message: &str, bound: Option<(&str, i64)>) {
        let mut error = json!({
            "type": kind, "loc": ["query", name], "msg": message, "input": self.last(name),
        });
        if let Some((key, limit)) = bound {
            error["ctx"] = json!({ key: limit });
        }
        self.errors.push(error);
    }

    /// Pydantic's integer text: Python's, with an optional zero fraction.
    fn int(&mut self, name: &str) -> Option<i64> {
        let text = self.last(name)?.trim();
        let whole = match text.split_once('.') {
            Some((whole, zeros)) if !zeros.is_empty() && zeros.bytes().all(|b| b == b'0') => whole,
            _ => text,
        };
        let number = py_int(whole);
        if number.is_none() {
            let message = "Input should be a valid integer, unable to parse string as an integer";
            self.invalid("int_parsing", name, message, None);
        }
        number
    }

    /// An integer from 1 to `most`, `default` when absent. The value of a failed one is
    /// never used: the errors answer first.
    fn within(&mut self, name: &str, default: u32, most: u32) -> u32 {
        let Some(number) = self.int(name) else {
            return default;
        };
        if number < 1 {
            let message = "Input should be greater than or equal to 1";
            self.invalid("greater_than_equal", name, message, Some(("ge", 1)));
        } else if number > i64::from(most) {
            let message = format!("Input should be less than or equal to {most}");
            let bound = Some(("le", i64::from(most)));
            self.invalid("less_than_equal", name, &message, bound);
        }
        u32::try_from(number).unwrap_or(default)
    }

    /// A bound on an `int4` column, held to the column's range.
    fn bound(&mut self, name: &str) -> Option<i32> {
        let number = self.int(name)?.clamp(i32::MIN.into(), i32::MAX.into());
        i32::try_from(number).ok()
    }

    fn flag(&mut self, name: &str) -> bool {
        let Some(text) = self.last(name) else {
            return false;
        };
        match text.to_ascii_lowercase().as_str() {
            "1" | "on" | "t" | "true" | "y" | "yes" => true,
            "0" | "off" | "f" | "false" | "n" | "no" => false,
            _ => {
                let message = "Input should be a valid boolean, unable to interpret input";
                self.invalid("bool_parsing", name, message, None);
                false
            }
        }
    }

    /// The 422 for the parameters that failed.
    fn checked(&self) -> Result<(), Stopped> {
        if self.errors.is_empty() {
            return Ok(());
        }
        let body = json!({ "detail": self.errors });
        Err(json_response(StatusCode::UNPROCESSABLE_ENTITY, &body).into())
    }

    /// An ID filter. One the hub cannot compare as a uuid fails the statement in Python.
    fn id(&self, name: &str) -> Result<Option<Uuid>, Stopped> {
        let value = self.last(name).filter(|value| !value.is_empty());
        let id = value.map(Uuid::try_parse).transpose();
        id.map_err(|_| internal_error().into())
    }

    /// A time filter. One the hub cannot read as a timestamp fails the statement in Python.
    fn time(&self, name: &str) -> Result<Option<DateTime<Utc>>, Stopped> {
        match self.last(name).filter(|value| !value.is_empty()) {
            Some(value) => timestamp(value)
                .map(Some)
                .ok_or_else(|| internal_error().into()),
            None => Ok(None),
        }
    }

    /// The cursor, whose two halves count only together.
    fn cursor(&self) -> Result<Option<SessionCursor>, Stopped> {
        let (Some(updated_at), Some(id)) = (self.last("cursor_updated_at"), self.last("cursor_id"))
        else {
            return Ok(None);
        };
        match (timestamp(updated_at), Uuid::try_parse(id)) {
            (Some(updated_at), Ok(id)) => Ok(Some(SessionCursor { updated_at, id })),
            _ => Err(internal_error().into()),
        }
    }
}

/// An ISO timestamp or date. One without an offset is UTC.
fn timestamp(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if let Ok(time) = DateTime::parse_from_rfc3339(text) {
        return Some(time.to_utc());
    }
    let naive = [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ]
    .iter()
    .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok());
    let midnight = || {
        NaiveDate::parse_from_str(text, "%Y-%m-%d")
            .ok()?
            .and_hms_opt(0, 0, 0)
    };
    naive.or_else(midnight).map(|time| time.and_utc())
}

fn confined_project(scope: ProjectScope) -> Option<Uuid> {
    match scope {
        ProjectScope::Unconfined => None,
        ProjectScope::Confined(project) => Some(project),
    }
}

/// A serialized reply with the time spent since `start`.
fn timed(body: Result<Value, serde_json::Error>, start: Instant) -> Response<Body> {
    let Ok(mut body) = body else {
        return internal_error();
    };
    body["response_time_ms"] = json!(start.elapsed().as_secs_f64() * 1000.0);
    json_response(StatusCode::OK, &body)
}

/// A view's error as these routes answer it: its detail when it carries one.
fn view_error(error: &DomainError) -> Response<Body> {
    let body = match error.detail() {
        Some(detail) => json!({ "detail": detail }),
        None => json!({ "detail": error.message() }),
    };
    json_response(domain_error::http::status(error.class()), &body)
}

async fn list_route(Reads(reads): Reads, request: Request) -> Response<Body> {
    list_reply(&reads, request)
        .await
        .unwrap_or_else(|reply| *reply)
}

async fn list_reply(reads: &ReadServices, request: Request) -> Result<Response<Body>, Stopped> {
    let start = Instant::now();
    let (scope, mut query) = admitted_query(&request)?;
    let limit = query.within("limit", 100, 1000);
    let mut filters = HttpListFilters {
        exclude_subagents: query.flag("exclude_subagents"),
        include_resumability: query.flag("include_resumability"),
        include_stored_parent: matches!(
            request.extensions().get::<Admission>(),
            Some(Admission::Admitted(
                Caller::ApiKey { .. } | Caller::BreakGlass
            ))
        ),
        session_seq_min: query.bound("session_seq_min"),
        session_seq_max: query.bound("session_seq_max"),
        task_ref_min: query.bound("task_ref_min"),
        task_ref_max: query.bound("task_ref_max"),
        ..HttpListFilters::default()
    };
    query.checked()?;
    filters.project_id = query.id("project_id")?.or(confined_project(scope));
    filters.machine_id = query.id("machine_id")?;
    // Compared in memory, so a value that is no uuid names no session.
    filters.current_session_id = query
        .last("current_session_id")
        .and_then(|id| Uuid::try_parse(id).ok());
    filters.status = query.text("status");
    filters.source = query.text("source");
    filters.cursor = query.cursor()?;
    filters.sources = query.all("sources");
    filters.statuses = query.all("status_in");
    filters.modes = query.all("mode");
    filters.models = query.all("model");
    filters.task_ref_roles = query.all("task_ref_role");
    filters.created_after = query.time("created_after")?;
    filters.created_before = query.time("created_before")?;
    let owners = ListOwners {
        agents: &*reads.agents,
        tasks: &*reads.tasks,
        pipelines: &*reads.pipelines,
        web_chat: &*reads.web_chat,
    };
    let machine = reads.serving_machine;
    let page = list_http_sessions(&reads.pool, &filters, limit, scope, machine, &owners)
        .await
        .map_err(|error| view_error(&error))?;
    Ok(timed(serde_json::to_value(page), start))
}

async fn usage_route(Reads(reads): Reads, request: Request) -> Response<Body> {
    usage_reply(&reads, request)
        .await
        .unwrap_or_else(|reply| *reply)
}

async fn usage_reply(reads: &ReadServices, request: Request) -> Result<Response<Body>, Stopped> {
    let (scope, mut query) = admitted_query(&request)?;
    let days = query.within("days", 1, 365);
    query.checked()?;
    let project = match query.id("project_id") {
        Ok(project) => project.or(confined_project(scope)),
        Err(_) => return Err(uncaught("usage project is not a uuid").into()),
    };
    let usage = reads
        .pool
        .transaction(None, async |tx| usage_breakdown(tx, project, days).await)
        .await
        .map_err(uncaught)?;
    let body = serde_json::to_value(usage).map_err(uncaught)?;
    Ok(json_response(StatusCode::OK, &body))
}

/// The global 500 of a route with no handler of its own.
fn uncaught(error: impl Display) -> Response<Body> {
    let (status, body) =
        domain_error::http::python::internal_500(&internal("sessions read", error));
    json_response(status, &body)
}

async fn detail_route(
    Reads(reads): Reads,
    UrlPath(session_id): UrlPath<String>,
    request: Request,
) -> Response<Body> {
    let start = Instant::now();
    let scope = match admitted_query(&request) {
        Ok((scope, _)) => scope,
        Err(reply) => return *reply,
    };
    let Ok(id) = Uuid::try_parse(&session_id) else {
        return internal_error();
    };
    let owners = DetailOwners {
        tasks: &*reads.tasks,
        memory: &*reads.memory,
        skills: &*reads.skills,
        variable_defaults: &*reads.variable_defaults,
        variables: &*reads.variables,
        commits: &*reads.commits,
        overrides: &*reads.overrides,
    };
    match session_detail(&reads.pool, id, scope, &owners).await {
        Ok(Some(session)) => {
            let session = serde_json::to_value(session);
            let body = session.map(|session| json!({"status": "success", "session": session}));
            timed(body, start)
        }
        Ok(None) => detail(StatusCode::NOT_FOUND, "Session not found"),
        Err(error) => view_error(&error),
    }
}

/// The checkout whose changes a session shows, once the caller's scope admits both.
async fn workspace(
    reads: &ReadServices,
    session_id: &str,
    scope: ProjectScope,
) -> Result<Workspace, Stopped> {
    let id = Uuid::try_parse(session_id).map_err(uncaught)?;
    let row = reads
        .pool
        .transaction(None, async |tx| session_row(tx, id).await)
        .await
        .map_err(|error: TransactionError| uncaught(error))?;
    let session = row.map(|row| CheckoutSession {
        id: row.id,
        project_id: row.project_id,
        machine_id: row.machine_id,
    });
    resolve_changes_workspace(session, reads.serving_machine, scope, &*reads.checkouts)
        .await
        .map_err(|error| view_error(&error).into())
}

async fn changes_route(
    Reads(reads): Reads,
    UrlPath(session_id): UrlPath<String>,
    request: Request,
) -> Response<Body> {
    let reply = async move {
        let (scope, _) = admitted_query(&request)?;
        let workspace = workspace(&reads, &session_id, scope).await?;
        let files = changed_files(&workspace)
            .await
            .map_err(|error| view_error(&error))?;
        let body = json!({"files": files, "checkout_mode": workspace.mode});
        Ok(json_response(StatusCode::OK, &body))
    };
    reply.await.unwrap_or_else(|reply: Stopped| *reply)
}

async fn diff_route(
    Reads(reads): Reads,
    UrlPath(session_id): UrlPath<String>,
    request: Request,
) -> Response<Body> {
    let reply = async move {
        let (scope, mut query) = admitted_query(&request)?;
        let path = query.last("path").map(str::to_owned);
        if path.is_none() {
            query.invalid("missing", "path", "Field required", None);
        }
        query.checked()?;
        let path = path.unwrap_or_default();
        let workspace = workspace(&reads, &session_id, scope).await?;
        let body = match file_diff(&workspace, &path).await {
            Ok(diff) => json!({"diff": diff, "path": path}),
            // A Git failure is an empty diff with its reason.
            Err(error) if error.class() == DomainErrorClass::Unavailable => {
                json!({"diff": "", "path": path, "error": error.message()})
            }
            Err(error) => return Err(view_error(&error).into()),
        };
        Ok(json_response(StatusCode::OK, &body))
    };
    reply.await.unwrap_or_else(|reply: Stopped| *reply)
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
async fn admitted_body(request: Request) -> Result<(Map<String, Value>, Confined), Stopped> {
    let (parts, body) = request.into_parts();
    let confined =
        admit(admission::of(&parts)).map_err(|refusal| Box::new(refusal.into_response()))?;
    let bytes = to_bytes(body, usize::MAX)
        .await
        .map_err(|_| Box::new(internal_error()))?;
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

async fn current_route(LookupPool(pool): LookupPool, request: Request) -> Response<Body> {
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
    // A confined body's project is the caller's own (admitted_body), so project_id is it.
    let found = pool
        .transaction(None, async |tx| {
            let mut row = find_current(tx, external_id, project_id, source).await?;
            if confined.is_some()
                && let Some(row) = &mut row
            {
                confine_parent(tx, row, project_id).await?;
            }
            Ok::<_, LookupError>(row)
        })
        .await;
    match found {
        Ok(row) => session_reply(row),
        Err(_) => internal_error(),
    }
}

async fn terminal_route(LookupPool(pool): LookupPool, request: Request) -> Response<Body> {
    let (body, confined) = match admitted_body(request).await {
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
    // A confined body's project is the caller's own (admitted_body), so project_id is it.
    let found = pool
        .transaction(None, async |tx| {
            let mut row = find_by_terminal_context(tx, project_id, parent_pid, context).await?;
            if confined.is_some()
                && let Some(row) = &mut row
            {
                confine_parent(tx, row, project_id).await?;
            }
            Ok::<_, LookupError>(row)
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
