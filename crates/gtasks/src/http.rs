//! The task reads over HTTP: `GET /api/tasks`, a task, its comments and its dependency tree
//! (`servers/routes/tasks.py:227-343`, `tasks_comment_routes.py:41-72`,
//! `tasks_dependency_routes.py:138-157`).
//!
//! A caller confined to one project lists only that project, and a task of another project
//! reads as missing. Every other caller reads across projects, as Python serves it.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Display;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{FromRef, Path, State};
use axum::http::header::{ALLOW, CONTENT_TYPE};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Response, StatusCode};
use axum::routing::{delete, get, post};
use gobby_core::admission::{self, Admission, Caller, Refusal, py_strip, query_pairs, scoped_get};
use gobby_core::family::FramePublisher;
use gobby_core::postgres_pool::{Pool, PooledClient};
use gobby_core::project::{find_project_root, read_project_id};
use gobby_core::session_ref::py_isdigit;
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use crate::detail::{resolve_mcp_task_reference, scoped_reference, task_comments};
use crate::graph::{DependencyDirection, enriched_dependency_tree};
use crate::mcp::{sort, task_type_filter_values};
use crate::query::{ListFilters, count_by_state, hydrate, list_tasks_snapshot};

#[path = "http_body.rs"]
mod body;
#[path = "http_claim.rs"]
pub(crate) mod claim;
#[path = "http_close.rs"]
mod close;
#[path = "http_lifecycle.rs"]
mod lifecycle;
#[path = "http_write.rs"]
mod write;

pub(crate) use close::check_proxied_close;

type Reads = Option<Arc<Pool>>;

/// What the start hook took from the context: the serve pool, the frame publisher
/// the task and comment writes broadcast through, the notifier and checkout probe a claim
/// uses, the closure evaluator a close and a delete's
/// vacated parent go through, and the daemon's home, which holds the machine id.
#[derive(Clone)]
pub(crate) struct Handles {
    pub(crate) pool: Reads,
    pub(crate) publisher: Option<Arc<dyn FramePublisher>>,
    pub(crate) assignment: Option<Arc<crate::AssignmentNotifierPort>>,
    pub(crate) probe: Option<Arc<crate::CheckoutProbePort>>,
    pub(crate) closure: Option<Arc<dyn crate::closure::ClosureEvaluator>>,
    pub(crate) home: Option<PathBuf>,
}

impl FromRef<Handles> for Reads {
    fn from_ref(handles: &Handles) -> Self {
        handles.pool.clone()
    }
}

/// The four read routes and the create, update, delete, edge and comment writes. axum
/// answers HEAD from a GET handler, so HEAD is refused by name.
pub(crate) fn router<S: Clone + Send + Sync + 'static>(handles: Handles) -> Router<S> {
    let only_get = |route: axum::routing::MethodRouter<Handles>| {
        route.head(method_not_allowed).fallback(method_not_allowed)
    };
    let router = Router::new()
        .route("/api/tasks", only_get(get(list).post(write::create)))
        .route(
            "/api/tasks/{task_id}",
            only_get(get(task).patch(write::update).delete(write::delete)),
        )
        .route(
            "/api/tasks/{task_id}/comments",
            only_get(get(comments).post(write::create_comment)),
        )
        .route(
            "/api/tasks/{task_id}/comments/{comment_id}",
            delete(write::delete_comment).fallback(method_not_allowed),
        )
        .route(
            "/api/tasks/{task_id}/dependencies",
            only_get(get(dependencies).post(write::add_edge)),
        )
        .route(
            "/api/tasks/{task_id}/dependencies/{depends_on_id}",
            delete(write::remove_edge).fallback(method_not_allowed),
        )
        .route(
            "/api/tasks/{task_id}/release-claim",
            post(lifecycle::release_claim),
        )
        .route("/api/tasks/{task_id}/escalate", post(lifecycle::escalate))
        .route(
            "/api/tasks/{task_id}/de-escalate",
            post(lifecycle::de_escalate),
        )
        .route("/api/tasks/{task_id}/reopen", post(lifecycle::reopen))
        .route("/api/tasks/{task_id}/close", post(close::close));
    let router = if handles.assignment.is_some() {
        router.route("/api/tasks/{task_id}/claim", post(claim::claim))
    } else {
        router
    };
    router.with_state(handles)
}

/// Starlette's 405: the GET route is the first registered on each path.
async fn method_not_allowed(method: Method) -> Response<Body> {
    let mut response = reply(
        StatusCode::METHOD_NOT_ALLOWED,
        &json!({"detail": "Method Not Allowed"}),
    );
    if method == Method::HEAD {
        *response.body_mut() = Body::empty();
    }
    response
        .headers_mut()
        .insert(ALLOW, HeaderValue::from_static("GET"));
    response
}

fn reply(status: StatusCode, body: &Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// Why a read answers no data.
enum Failure {
    /// FastAPI's `HTTPException`, or its validation errors.
    Detail(StatusCode, Value),
    Refused(Refusal),
    /// No pool, or no connection from it.
    Unavailable,
    Internal,
}

impl Failure {
    /// A `ValueError` the route answers with `status`.
    fn value_error(status: StatusCode, message: String) -> Self {
        Self::Detail(status, Value::String(message))
    }

    /// The bodies of Python's global exception handler (`servers/exception_handlers.py:107-146`)
    /// for the last two.
    fn into_response(self) -> Response<Body> {
        match self {
            Self::Detail(status, detail) => reply(status, &json!({"detail": detail})),
            Self::Refused(refusal) => refusal.into_response(),
            Self::Unavailable => reply(
                StatusCode::SERVICE_UNAVAILABLE,
                &json!({"status": "error", "message": "Hub temporarily unavailable"}),
            ),
            Self::Internal => reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({
                    "status": "error",
                    "message": "Internal server error",
                    "error_logged": true,
                }),
            ),
        }
    }
}

fn answer(result: Result<Value, Failure>) -> Response<Body> {
    match result {
        Ok(body) => reply(StatusCode::OK, &body),
        Err(failure) => failure.into_response(),
    }
}

fn internal(error: impl Display) -> Failure {
    tracing::error!(target: "gobby.tasks", "a native task read failed: {error}");
    Failure::Internal
}

async fn connect(pool: &Reads) -> Result<PooledClient, Failure> {
    let pool = pool.as_ref().ok_or(Failure::Unavailable)?;
    pool.get().await.map_err(|error| {
        tracing::warn!(target: "gobby.tasks", "no hub connection for a task read: {error}");
        Failure::Unavailable
    })
}

/// The project a confined caller is held to, `None` for any other admitted caller. A caller
/// that was not admitted, a renewal or a runtime grant is refused.
fn confined(parts: &Parts) -> Result<Option<&str>, Failure> {
    match admission::of(parts) {
        Admission::Admitted(Caller::BrowserConfined(claim)) => Ok(Some(&claim.project_id)),
        Admission::Admitted(
            Caller::ApiKey { .. }
            | Caller::BreakGlass
            | Caller::Browser { .. }
            | Caller::Agent(_)
            | Caller::Internal { .. }
            | Caller::DaemonOwned { .. },
        ) => Ok(None),
        // An expired bearer renews only on the runtime handshake; anywhere else it is the
        // expired token it is.
        Admission::Admitted(Caller::AgentRenewal(_)) => Err(Failure::Refused(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("capability_expired"),
        ))),
        // The task family binds no runtime-grant route.
        Admission::Admitted(Caller::RuntimeGrant(_)) => Err(Failure::Refused(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("route_not_permitted"),
        ))),
        Admission::Rejected(refusal) => Err(Failure::Refused(refusal.clone())),
        Admission::Unauthenticated => Err(Failure::Refused(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("missing_auth"),
        ))),
    }
}

// ---------------------------------------------------------------------------------------------
// Query parameters
// ---------------------------------------------------------------------------------------------

/// The query parameters as FastAPI validates them: the last value of a repeated parameter
/// counts, and every refused parameter is reported, in the order the route declares them.
/// A refusal answers the `Validation` class's 400 with FastAPI's `detail` list unchanged,
/// where Python answers 422 (`docs/contracts/domain-errors.md:121-124`).
struct Query {
    pairs: Vec<(String, String)>,
    errors: Vec<Value>,
}

impl Query {
    fn of(parts: &Parts) -> Self {
        Self {
            pairs: parts.uri.query().map(query_pairs).unwrap_or_default(),
            errors: Vec::new(),
        }
    }

    fn text(&self, name: &str) -> Option<String> {
        let pair = self.pairs.iter().rev().find(|(key, _)| key == name);
        pair.map(|(_, value)| value.clone())
    }

    fn refuse(&mut self, kind: &str, name: &str, message: &str, input: &str, ctx: Option<Value>) {
        let mut error = json!({
            "type": kind,
            "loc": ["query", name],
            "msg": message,
            "input": input,
        });
        if let Some(ctx) = ctx {
            error["ctx"] = ctx;
        }
        self.errors.push(error);
    }

    fn int(&mut self, name: &str) -> Option<i64> {
        let text = self.text(name)?;
        match python_int(&text) {
            Ok(value) => Some(value),
            Err((kind, message)) => {
                self.refuse(kind, name, message, &text, None);
                None
            }
        }
    }

    /// An integer with a default, held to `least` and, when given, `most`.
    fn bounded(&mut self, name: &str, default: i64, least: i64, most: Option<i64>) -> i64 {
        let Some(value) = self.int(name) else {
            return default;
        };
        let text = self.text(name).unwrap_or_default();
        if let Some(most) = most.filter(|most| value > *most) {
            let message = format!("Input should be less than or equal to {most}");
            self.refuse(
                "less_than_equal",
                name,
                &message,
                &text,
                Some(json!({"le": most})),
            );
        } else if value < least {
            let message = format!("Input should be greater than or equal to {least}");
            let ctx = Some(json!({"ge": least}));
            self.refuse("greater_than_equal", name, &message, &text, ctx);
        }
        value
    }

    fn bool(&mut self, name: &str) -> Option<bool> {
        let text = self.text(name)?;
        match text.to_ascii_lowercase().as_str() {
            "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
            "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
            _ => {
                let message = "Input should be a valid boolean, unable to interpret input";
                self.refuse("bool_parsing", name, message, &text, None);
                None
            }
        }
    }

    /// One of `choices`, which `expected` names in pydantic's words.
    fn literal(&mut self, name: &str, choices: &[&str], expected: &str) -> Option<String> {
        let text = self.text(name)?;
        if choices.contains(&text.as_str()) {
            return Some(text);
        }
        let message = format!("Input should be {expected}");
        let ctx = Some(json!({"expected": expected}));
        self.refuse("literal_error", name, &message, &text, ctx);
        None
    }

    fn finish(self) -> Result<(), Failure> {
        if self.errors.is_empty() {
            return Ok(());
        }
        Err(Failure::Detail(
            StatusCode::BAD_REQUEST,
            Value::Array(self.errors),
        ))
    }
}

/// pydantic's integer reading of a string: surrounding whitespace, one sign, ASCII digits with
/// single underscores between them, and a fraction of zeros. A value past `i64` saturates,
/// which every bound and every stored value lies within. The error is its type and message.
fn python_int(text: &str) -> Result<i64, (&'static str, &'static str)> {
    const MALFORMED: (&str, &str) = (
        "int_parsing",
        "Input should be a valid integer, unable to parse string as an integer",
    );
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let digits = match digits.split_once('.') {
        Some((whole, zeros)) if !zeros.is_empty() && zeros.bytes().all(|byte| byte == b'0') => {
            whole
        }
        Some(_) => return Err(MALFORMED),
        None => digits,
    };
    let groups_ok = digits
        .split('_')
        .all(|group| !group.is_empty() && group.bytes().all(|byte| byte.is_ascii_digit()));
    if !groups_ok {
        return Err(MALFORMED);
    }
    // pydantic-core's own limit on an integer string.
    if text.len() > 4300 {
        return Err((
            "int_parsing_size",
            "Unable to parse input string as an integer, exceeded maximum size",
        ));
    }
    let magnitude = digits
        .bytes()
        .filter(u8::is_ascii_digit)
        .fold(0_i64, |value, digit| {
            value
                .saturating_mul(10)
                .saturating_add(i64::from(digit - b'0'))
        });
    Ok(if negative { -magnitude } else { magnitude })
}

// ---------------------------------------------------------------------------------------------
// Projects and tasks
// ---------------------------------------------------------------------------------------------

/// `_resolve_project` (`tasks.py:127-132`): the named project, else the request's, else the
/// daemon checkout's. A confined caller has its claimed project whatever the request names.
/// The inner error is Python's `str(exc)`.
async fn project(
    client: &Client,
    parts: &Parts,
    confined: Option<&str>,
    named: Option<String>,
) -> Result<Result<String, String>, Failure> {
    let named = match confined {
        Some(claim) => Some(claim.to_owned()),
        None => named.filter(|id| !id.is_empty()),
    };
    let id = match named {
        Some(id) => id,
        None => match request_project(client, &parts.headers).await? {
            Some(id) => id,
            None => match daemon_project() {
                Ok(id) => id,
                Err(message) => return Ok(Err(message)),
            },
        },
    };
    if let Ok(uuid) = Uuid::parse_str(&id) {
        let found = client
            .query_opt("SELECT 1 FROM projects WHERE id = $1", &[&uuid])
            .await
            .map_err(internal)?;
        if found.is_some() {
            return Ok(Ok(uuid.to_string()));
        }
    }
    Ok(Err(format!("Project not found: {id}")))
}

/// The project `ProjectContextMiddleware` binds (`servers/middleware/project_context.py:90-144`):
/// the header session's, else the one the project header names.
async fn request_project(client: &Client, headers: &HeaderMap) -> Result<Option<String>, Failure> {
    let header = |name: &str| {
        let value = headers.get(name)?;
        let text: String = value
            .as_bytes()
            .iter()
            .map(|&byte| char::from(byte))
            .collect();
        (!text.is_empty()).then_some(text)
    };
    if let Some(session) = header("x-gobby-session-id").and_then(|id| Uuid::parse_str(&id).ok()) {
        let row = client
            .query_opt("SELECT project_id FROM sessions WHERE id = $1", &[&session])
            .await
            .map_err(internal)?;
        let project: Option<Uuid> = match row {
            Some(row) => row.try_get(0).map_err(internal)?,
            None => None,
        };
        if let Some(project) = project {
            return Ok(Some(project.to_string()));
        }
    }
    Ok(header("x-gobby-project-id"))
}

/// The daemon's own project: `GOBBY_PROJECT_ID`, else its working directory's checkout
/// (`servers/http.py:648-688`). The Python worker inherits both from this process.
fn daemon_project() -> Result<String, String> {
    if let Some(id) = std::env::var("GOBBY_PROJECT_ID")
        .ok()
        .filter(|id| !id.is_empty())
    {
        return Ok(id);
    }
    let directory = std::env::current_dir().unwrap_or_default();
    find_project_root(&directory)
        .and_then(|root| read_project_id(&root).ok())
        .ok_or_else(|| {
            format!(
                "No .gobby/project.json found in {} or parents. Run 'gobby init' to initialize a \
                 project.",
                directory.display()
            )
        })
}

/// `_resolve_task` (`tasks.py:134-145`): the task's full projection. A number resolves in the
/// request's project and any other reference across projects. The inner error is Python's
/// `str(exc)`.
async fn find_task(
    client: &Client,
    parts: &Parts,
    confined: Option<&str>,
    reference: &str,
) -> Result<Result<Value, String>, Failure> {
    let reference = py_strip(reference);
    if reference.is_empty() {
        return Ok(Err("task_id must be non-empty".to_owned()));
    }
    let numbered = reference.starts_with('#') || py_isdigit(reference);
    let resolved = if numbered {
        match project(client, parts, confined, None).await? {
            Ok(project) => scoped_reference(client, reference, &project).await,
            Err(message) => return Ok(Err(message)),
        }
    } else {
        resolve_mcp_task_reference(client, reference, None).await
    };
    let id = match resolved.map_err(internal)? {
        Ok(id) => Uuid::parse_str(&id).map_err(internal)?,
        Err(message) => return Ok(Err(message)),
    };
    let mut rows = hydrate(client, &[id]).await.map_err(internal)?;
    Ok(match rows.pop() {
        Some((full, _)) => Ok(full),
        None => Err(format!("Task {reference} not found")),
    })
}

/// The task `reference` names, admitted for the caller. An unresolved reference answers
/// `missing` with Python's text, except that a confined caller gets the guard's 404, the
/// same for a foreign task as for an absent one.
async fn admitted_task(
    client: &Client,
    parts: &Parts,
    reference: &str,
    missing: StatusCode,
) -> Result<Value, Failure> {
    let confined = confined(parts)?;
    let mut failure = None;
    let slot = &mut failure;
    let admitted = scoped_get(parts, move || async move {
        match find_task(client, parts, confined, reference).await {
            // A task is never global, so it always names its project: one without a
            // project names none a confined caller holds.
            Ok(Ok(task)) => {
                let project = task["project_id"].as_str().unwrap_or_default().to_owned();
                Ok(Some((task, Some(project))))
            }
            Ok(Err(message)) => {
                *slot = Some(Failure::value_error(missing, message));
                Ok(None)
            }
            Err(error) => {
                *slot = Some(error);
                Err(())
            }
        }
    })
    .await;
    match (admitted, failure) {
        (Ok(task), _) => Ok(task.into_inner()),
        (Err(_), Some(failure)) if confined.is_none() => Err(failure),
        (Err(refusal), _) => Err(Failure::Refused(refusal)),
    }
}

/// `_apply_owner_ref` (`tasks.py:167-212`): each task's owning session with a readable ref. As
/// in Python, a failed lookup leaves the bare session id.
async fn add_owner_refs(client: &Client, tasks: &mut [Value]) {
    owner_refs(Some(client), tasks).await;
}

/// [`add_owner_refs`], where no client is a failed lookup.
async fn owner_refs(client: Option<&Client>, tasks: &mut [Value]) {
    let owner = |task: &Value| {
        [
            &task["state"]["owner_session_id"],
            &task["claimed_by_session_id"],
        ]
        .into_iter()
        .find_map(|id| id.as_str().filter(|id| !id.is_empty()))
        .map(str::to_owned)
    };
    let ids: BTreeSet<String> = tasks.iter().filter_map(owner).collect();
    let mut sessions: HashMap<String, (String, Option<String>)> = HashMap::new();
    if !ids.is_empty()
        && let Some(client) = client
    {
        match session_refs(client, ids.into_iter().collect()).await {
            Ok(found) => sessions = found,
            Err(error) => {
                tracing::debug!(target: "gobby.tasks", "task owners are unresolved: {error}");
            }
        }
    }
    for task in tasks {
        task["owner_session_ref"] = match owner(task) {
            None => Value::Null,
            Some(id) => {
                let (reference, source) = sessions
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| (id.clone(), None));
                json!({"session_id": id, "ref": reference, "source": source})
            }
        };
    }
}

/// `Session.ref` and the source of each session: `<project>#N`, or the id without a number.
pub(crate) async fn session_refs(
    client: &impl tokio_postgres::GenericClient,
    ids: Vec<String>,
) -> Result<HashMap<String, (String, Option<String>)>, tokio_postgres::Error> {
    let rows = client
        .query(
            "SELECT s.id::text, s.seq_num, s.project_id::text, p.name, s.source
             FROM sessions s LEFT JOIN projects p ON p.id = s.project_id
             WHERE s.id::text = ANY($1)",
            &[&ids],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let id: String = row.try_get(0)?;
            let number: Option<i32> = row.try_get(1)?;
            let project: String = row.try_get(2)?;
            let name: Option<String> = row.try_get(3)?;
            let reference = match number {
                None => id.clone(),
                Some(number) => {
                    let name = name
                        .as_deref()
                        .map(py_strip)
                        .filter(|name| !name.is_empty());
                    format!("{}#{number}", name.unwrap_or(&project))
                }
            };
            Ok((id, (reference, row.try_get(4)?)))
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------------------------

async fn list(State(pool): State<Reads>, parts: Parts) -> Response<Body> {
    answer(read_list(&pool, &parts).await)
}

async fn read_list(pool: &Reads, parts: &Parts) -> Result<Value, Failure> {
    let confined = confined(parts)?;
    let mut query = Query::of(parts);
    let claimed = query.bool("claimed");
    let closed = query.bool("closed");
    let state = query.literal(
        "state",
        &[
            "open",
            "in_progress",
            "blocked",
            "needs_human",
            "escalated",
            "deferred",
            "closed",
        ],
        "'open', 'in_progress', 'blocked', 'needs_human', 'escalated', 'deferred' or 'closed'",
    );
    let priority = query.int("priority");
    let limit = query.bounded("limit", 50, 1, Some(1000));
    let offset = query.bounded("offset", 0, 0, None);
    let named = query.text("project_id");
    let filter = |name: &str| query.text(name).filter(|text| !text.is_empty());
    let (task_type, label) = (filter("task_type"), filter("label"));
    let (parent, search) = (filter("parent_task_id"), filter("search"));
    let sort_by = query.text("sort_by");
    let descending = query
        .text("sort_order")
        .is_some_and(|order| order.to_lowercase() == "desc");
    query.finish()?;

    let refused = |message| Failure::value_error(StatusCode::BAD_REQUEST, message);
    let mut client = connect(pool).await?;
    let project = project(&client, parts, confined, named)
        .await?
        .map_err(refused)?;
    let task_types = task_type
        .as_deref()
        .map(task_type_filter_values)
        .transpose()
        .map_err(refused)?;
    let filters = ListFilters {
        project: Some(&project),
        parent: parent.as_deref(),
        // A priority past the column's range matches no task.
        priority: priority.map(|value| i32::try_from(value).unwrap_or(i32::MIN)),
        claimed,
        closed,
        task_types: task_types.as_deref(),
        label: label.as_deref(),
        title_contains: search.as_deref(),
        state: state.as_deref(),
        sort: sort(sort_by.as_deref()).map_err(refused)?,
        descending,
        ..ListFilters::default()
    };
    let size = |value: i64| usize::try_from(value).unwrap_or(usize::MAX);
    let page = list_tasks_snapshot(&mut client, &filters, size(limit), size(offset))
        .await
        .map_err(internal)?;
    let mut tasks: Vec<Value> = page.rows.into_iter().map(|(_, brief)| brief).collect();
    add_owner_refs(&client, &mut tasks).await;
    let stats = count_by_state(&client, &project).await.map_err(internal)?;
    Ok(json!({
        "tasks": tasks,
        "total": page.total,
        "stats": stats,
        "limit": limit,
        "offset": offset,
    }))
}

async fn task(
    State(pool): State<Reads>,
    Path(reference): Path<String>,
    parts: Parts,
) -> Response<Body> {
    let read = async {
        let client = connect(&pool).await?;
        let mut task = admitted_task(&client, &parts, &reference, StatusCode::NOT_FOUND).await?;
        add_owner_refs(&client, std::slice::from_mut(&mut task)).await;
        Ok(task)
    };
    answer(read.await)
}

/// This route returns the stored datetimes as they are, and pydantic writes a UTC one with `Z`
/// (recording `tasks_http_comments_list_paged_thread`).
async fn comments(
    State(pool): State<Reads>,
    Path(reference): Path<String>,
    parts: Parts,
) -> Response<Body> {
    let read = async {
        let mut query = Query::of(&parts);
        let limit = query.bounded("limit", 50, 1, Some(500));
        let offset = query.bounded("offset", 0, 0, None);
        query.finish()?;
        let client = connect(&pool).await?;
        // This route answers the resolver's `ValueError` with 400.
        let task = admitted_task(&client, &parts, &reference, StatusCode::BAD_REQUEST).await?;
        let mut page = task_comments(&client, id(&task), limit, offset)
            .await
            .map_err(internal)?;
        page["comments"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .for_each(zulu_times);
        Ok(page)
    };
    answer(read.await)
}

/// A row's timestamps as FastAPI encodes a UTC datetime: `Z`, not `+00:00`.
fn zulu_times(row: &mut Value) {
    for field in ["created_at", "updated_at"] {
        if let Some(utc) = row[field]
            .as_str()
            .and_then(|text| text.strip_suffix("+00:00"))
        {
            row[field] = Value::String(format!("{utc}Z"));
        }
    }
}

async fn dependencies(
    State(pool): State<Reads>,
    Path(reference): Path<String>,
    parts: Parts,
) -> Response<Body> {
    let read = async {
        let mut query = Query::of(&parts);
        let direction = query.literal(
            "direction",
            &["blockers", "blocking", "both"],
            "'blockers', 'blocking' or 'both'",
        );
        let depth = query.bounded("max_depth", 10, 1, Some(50));
        query.finish()?;
        let direction = match direction.as_deref() {
            Some("blockers") => DependencyDirection::Blockers,
            Some("blocking") => DependencyDirection::Blocking,
            _ => DependencyDirection::Both,
        };
        let client = connect(&pool).await?;
        let task = admitted_task(&client, &parts, &reference, StatusCode::NOT_FOUND).await?;
        let depth = usize::try_from(depth).unwrap_or_default();
        enriched_dependency_tree(&client, id(&task), direction, depth, confined(&parts)?)
            .await
            .map_err(internal)
    };
    answer(read.await)
}

fn id(task: &Value) -> &str {
    task["id"].as_str().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gobby_core::admission::AgentClaims;
    use gobby_core::admission::grant::{GrantBearer, RuntimeGrantCaller};
    use gobby_core::grant::{DirectConnections, managed_direct_grant};

    #[tokio::test]
    async fn task_list_refuses_route_limited_callers() {
        let renewal = Caller::AgentRenewal(AgentClaims {
            kind: "session".into(),
            session_id: "test-session".into(),
            project_id: "test-project".into(),
            machine_id: "test-machine".into(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 1_700_000_000,
            exp: 1_700_003_600,
        });
        let grant = managed_direct_grant(
            "test-project",
            "test-machine",
            &DirectConnections::postgres("postgresql://fixture@127.0.0.1:1/fixture"),
        );
        let runtime = Caller::RuntimeGrant(Box::new(RuntimeGrantCaller {
            principal: grant.principal.clone(),
            grant,
            bearer: GrantBearer::BreakGlass,
        }));

        for (caller, code) in [
            (renewal, "capability_expired"),
            (runtime, "route_not_permitted"),
        ] {
            let (mut parts, ()) = axum::http::Request::get("/api/tasks")
                .body(())
                .expect("a task list request")
                .into_parts();
            parts.extensions.insert(Admission::Admitted(caller));
            let response = list(State(None), parts).await;
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .expect("a short refusal body");
            let body: Value = serde_json::from_slice(&body).expect("a JSON refusal");
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
            assert_eq!(body, json!({"error": "Request rejected", "code": code}));
        }
    }

    /// The answers of FastAPI 0.136.1 with pydantic 2.12.5 for `limit: int`.
    #[test]
    fn integers_read_as_pydantic_reads_them() {
        for (text, value) in [
            ("1.0", 1),
            ("1.00", 1),
            (" 5 ", 5),
            ("\n5", 5),
            ("\u{a0}5", 5),
            ("+5", 5),
            ("-0", 0),
            ("007", 7),
            ("1_0", 10),
            ("1_0.0", 10),
            ("00_1", 1),
            ("+0_1", 1),
            ("9999999999999999999999999", i64::MAX),
            ("-9999999999999999999999999", -i64::MAX),
        ] {
            assert_eq!(python_int(text), Ok(value), "{text:?}");
        }
        for text in [
            "", " ", "abc", "1.", ".0", "1.5", "1__0", "_1", "-_1", "1e2", "0x10", "\u{665}",
            "5\0", "--5", "-", "+-5",
        ] {
            let kind = python_int(text).map_err(|(kind, _)| kind);
            assert_eq!(kind, Err("int_parsing"), "{text:?}");
        }
        let long = python_int(&"9".repeat(4301)).map_err(|(kind, _)| kind);
        assert_eq!(long, Err("int_parsing_size"));
    }

    /// FastAPI's answer to `claimed=x&state=z&priority=p&limit=0&offset=-1&limit=1001`: every
    /// error in declaration order, and the last of a repeated parameter.
    #[test]
    fn every_refused_parameter_is_reported() {
        let (parts, ()) = axum::http::Request::get(
            "/api/tasks?claimed=x&closed=Y&state=z&priority=p&limit=0&offset=-1&limit=1001",
        )
        .body(())
        .expect("a request")
        .into_parts();
        let mut query = Query::of(&parts);
        assert_eq!(query.bool("claimed"), None);
        assert_eq!(query.bool("closed"), Some(true));
        assert_eq!(query.literal("state", &["open"], "'open'"), None);
        assert_eq!(query.int("priority"), None);
        query.bounded("limit", 50, 1, Some(1000));
        query.bounded("offset", 0, 0, None);
        assert_eq!(
            Value::Array(query.errors),
            json!([
                {"type": "bool_parsing", "loc": ["query", "claimed"], "input": "x",
                 "msg": "Input should be a valid boolean, unable to interpret input"},
                {"type": "literal_error", "loc": ["query", "state"], "input": "z",
                 "msg": "Input should be 'open'", "ctx": {"expected": "'open'"}},
                {"type": "int_parsing", "loc": ["query", "priority"], "input": "p",
                 "msg": "Input should be a valid integer, unable to parse string as an integer"},
                {"type": "less_than_equal", "loc": ["query", "limit"], "input": "1001",
                 "msg": "Input should be less than or equal to 1000", "ctx": {"le": 1000}},
                {"type": "greater_than_equal", "loc": ["query", "offset"], "input": "-1",
                 "msg": "Input should be greater than or equal to 0", "ctx": {"ge": 0}},
            ])
        );
    }
}
