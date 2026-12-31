//! Router for operator-only task operations, mounted at the Verbs checkpoint.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Response, StatusCode, header};
use axum::routing::post;
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::postgres_pool::Pool;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use uuid::Uuid;

use super::{Selection, authorize, resolve_prefix, snapshot};
use crate::commits::{
    CommitError, MACHINE_MISMATCH, operator_auto_link, operator_link, operator_unlink,
};
use crate::query::{ListFilters, PageLimit, TaskQueue};

const PROJECT_HEADER: &str = "x-gobby-project-id";
// Match Axum's default body limit for JSON extractors.
const BODY_LIMIT: usize = 2 * 1024 * 1024;

pub fn router<S: Clone + Send + Sync + 'static>(
    pool: Arc<Pool>,
    current_machine: &str,
) -> Router<S> {
    let reads: Router<S> = Router::new()
        .route("/api/operator/tasks/list", post(list))
        .route("/api/operator/tasks/resolve", post(resolve))
        .with_state(pool.clone());
    reads.merge(
        Router::new()
            .route("/api/operator/tasks/commit/auto", post(commit_auto))
            .route("/api/operator/tasks/commit/link", post(commit_link))
            .route("/api/operator/tasks/commit/unlink", post(commit_unlink))
            .with_state::<S>(CommitState {
                pool,
                machine: Arc::from(current_machine),
            }),
    )
}

#[derive(Clone)]
struct CommitState {
    pool: Arc<Pool>,
    machine: Arc<str>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AutoRequest {
    task_id: Option<String>,
    since: Option<String>,
    project_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkRequest {
    task_id: String,
    commit_sha: String,
    project_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnlinkRequest {
    task_id: String,
    commit_sha: String,
    reason: String,
    project_path: Option<String>,
}

async fn commit_auto(State(state): State<CommitState>, request: Request) -> Response<Body> {
    let (project, payload) = match commit_request::<AutoRequest>(&state, request).await {
        Ok(request) => request,
        Err(refusal) => return refusal.into_response(),
    };
    commit_response(
        operator_auto_link(
            &state.pool,
            &project,
            &state.machine,
            payload.task_id.as_deref(),
            payload.since.as_deref(),
            payload.project_path.as_deref(),
        )
        .await,
    )
}

async fn commit_link(State(state): State<CommitState>, request: Request) -> Response<Body> {
    let (project, payload) = match commit_request::<LinkRequest>(&state, request).await {
        Ok(request) => request,
        Err(refusal) => return refusal.into_response(),
    };
    commit_response(
        operator_link(
            &state.pool,
            &project,
            &state.machine,
            &payload.task_id,
            &payload.commit_sha,
            payload.project_path.as_deref(),
        )
        .await,
    )
}

async fn commit_unlink(State(state): State<CommitState>, request: Request) -> Response<Body> {
    let (project, payload) = match commit_request::<UnlinkRequest>(&state, request).await {
        Ok(request) => request,
        Err(refusal) => return refusal.into_response(),
    };
    commit_response(
        operator_unlink(
            &state.pool,
            &project,
            &state.machine,
            &payload.task_id,
            &payload.commit_sha,
            &payload.reason,
            payload.project_path.as_deref(),
        )
        .await,
    )
}

async fn commit_request<T: DeserializeOwned>(
    state: &CommitState,
    request: Request,
) -> Result<(String, T), Refusal> {
    let (parts, body) = request.into_parts();
    let admission = admission::of(&parts);
    authorize(admission)?;
    if let Admission::Admitted(Caller::ApiKey { machine_id, .. }) = admission
        && machine_id != state.machine.as_ref()
    {
        return Err(Refusal::new(StatusCode::FORBIDDEN, Some(MACHINE_MISMATCH)));
    }
    let project = project_scope(&parts.headers, false)?.ok_or_else(bad_request)?;
    Ok((project, parse_body(body).await?))
}

fn commit_response(result: Result<impl Serialize, CommitError>) -> Response<Body> {
    match result {
        Ok(value) => json_response(&value),
        Err(CommitError::Refused { code, message, .. }) => {
            json_response(&json!({ "error": message, "error_code": code }))
        }
        Err(_) => Err(Refusal::new(
            StatusCode::SERVICE_UNAVAILABLE,
            Some("operator_task_write_unavailable"),
        )),
    }
    .unwrap_or_else(Refusal::into_response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListRequest {
    limit: i64,
    priority: Option<i32>,
    task_type: Option<String>,
    claimed: Option<bool>,
    closed: Option<bool>,
    escalated: Option<bool>,
    state: Option<String>,
    queue: Option<Queue>,
    #[serde(default)]
    all_projects: bool,
    #[serde(default)]
    include_ancestors: bool,
    #[serde(default)]
    display: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Queue {
    Ready,
    Blocked,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrefixRequest {
    prefix: String,
}

async fn list(State(pool): State<Arc<Pool>>, request: Request) -> Response<Body> {
    read_list(&pool, request)
        .await
        .unwrap_or_else(Refusal::into_response)
}

async fn resolve(State(pool): State<Arc<Pool>>, request: Request) -> Response<Body> {
    read_prefix(&pool, request)
        .await
        .unwrap_or_else(Refusal::into_response)
}

async fn read_list(pool: &Pool, request: Request) -> Result<Response<Body>, Refusal> {
    let (headers, query) = authenticated_body::<ListRequest>(request).await?;
    let project = project_scope(&headers, query.all_projects)?;
    let task_types = query
        .task_type
        .as_deref()
        .filter(|task_type| !task_type.is_empty())
        .map(|task_type| [task_type]);
    let filters = ListFilters {
        project: project.as_deref(),
        priority: query.priority,
        task_types: task_types.as_ref().map(|task_types| task_types.as_slice()),
        claimed: query.claimed,
        closed: query.closed,
        escalated: query.escalated,
        state: query.state.as_deref(),
        ..ListFilters::default()
    };
    let selection = match query.queue {
        Some(Queue::Ready) => Selection::Queue(TaskQueue::Ready, query.limit),
        Some(Queue::Blocked) => Selection::Queue(TaskQueue::Blocked, query.limit),
        None => Selection::List(list_limit(query.limit, query.closed == Some(true))?),
    };
    let mut client = pool.get().await.map_err(|_| unavailable())?;
    let listing = snapshot(
        &mut client,
        &filters,
        selection,
        query.include_ancestors,
        query.display,
    )
    .await
    .map_err(|_| unavailable())?;
    json_response(&listing)
}

fn list_limit(limit: i64, closed: bool) -> Result<PageLimit, Refusal> {
    // The legacy closed query uses SQL LIMIT. Hierarchy lists use Python slicing.
    if closed {
        return usize::try_from(limit)
            .map(PageLimit::Count)
            .map_err(|_| bad_request());
    }
    let size = usize::try_from(limit.unsigned_abs()).unwrap_or(usize::MAX);
    Ok(match limit {
        0 => PageLimit::Count(usize::MAX),
        1.. => PageLimit::Count(size),
        _ => PageLimit::OmitTail(size),
    })
}

async fn read_prefix(pool: &Pool, request: Request) -> Result<Response<Body>, Refusal> {
    let (_, query) = authenticated_body::<PrefixRequest>(request).await?;
    let client = pool.get().await.map_err(|_| unavailable())?;
    let matches = resolve_prefix(&client, &query.prefix)
        .await
        .map_err(|_| unavailable())?;
    json_response(&matches)
}

async fn authenticated_body<T: DeserializeOwned>(
    request: Request,
) -> Result<(HeaderMap, T), Refusal> {
    let (parts, body) = request.into_parts();
    authorize(admission::of(&parts))?;
    Ok((parts.headers, parse_body(body).await?))
}

async fn parse_body<T: DeserializeOwned>(body: Body) -> Result<T, Refusal> {
    let bytes = to_bytes(body, BODY_LIMIT)
        .await
        .map_err(|_| bad_request())?;
    serde_json::from_slice(&bytes).map_err(|_| bad_request())
}

fn project_scope(headers: &HeaderMap, all_projects: bool) -> Result<Option<String>, Refusal> {
    match (headers.get(PROJECT_HEADER), all_projects) {
        (None, true) => Ok(None),
        (Some(project), false) => project
            .to_str()
            .ok()
            .and_then(|text| Uuid::parse_str(text).ok())
            .map(|id| Some(id.to_string()))
            .ok_or_else(bad_request),
        (None, false) | (Some(_), true) => Err(bad_request()),
    }
}

fn json_response(body: &impl Serialize) -> Result<Response<Body>, Refusal> {
    let body = serde_json::to_vec(body).map_err(|_| unavailable())?;
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    Ok(response)
}

fn bad_request() -> Refusal {
    Refusal::new(
        StatusCode::BAD_REQUEST,
        Some("invalid_operator_task_request"),
    )
}

fn unavailable() -> Refusal {
    Refusal::new(
        StatusCode::SERVICE_UNAVAILABLE,
        Some("operator_task_read_unavailable"),
    )
}
