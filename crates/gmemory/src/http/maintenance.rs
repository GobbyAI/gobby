use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Query, Request, State},
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{InvalidateError, Maintenance, MaintenanceBinding, absent_project, graph_jobs};
use crate::{
    graph::prompts::PromptError,
    http::{ReadyState, admission, admit_ready, not_ready},
    store::StoreError,
};

type Reply = Result<Json<Value>, (StatusCode, Json<Value>)>;
const INVALIDATE: &str = "/api/memories/invalidate";
const RECONCILE: &str = "/api/memories/reconcile";
const REINDEX: &str = "/api/memories/embeddings/reindex";
const CROSSREFS: &str = "/api/memories/crossrefs/rebuild";
const BACKFILL_LESSONS: &str = "/api/memories/backfill-unscoped-lessons";
const STATUS: &str = "/api/memories/graph/rebuild/status";

#[derive(Deserialize)]
struct ProjectQuery {
    project_id: Option<String>,
}

#[derive(Deserialize)]
struct ReconcileQuery {
    dry_run: Option<String>,
}

#[derive(Deserialize)]
struct StatusQuery {
    job_id: Option<String>,
}

pub(crate) fn maintenance_claims(method: &Method, path: &str) -> bool {
    status_claims(method, path)
        || (*method == Method::POST
            && (matches!(
                path,
                INVALIDATE | RECONCILE | REINDEX | CROSSREFS | BACKFILL_LESSONS
            ) || graph_jobs::claims(path)))
}

pub(crate) fn status_claims(method: &Method, path: &str) -> bool {
    *method == Method::GET && path == STATUS
}

pub(crate) fn maintenance_router<S: Clone + Send + Sync + 'static>(
    binding: MaintenanceBinding,
    ready: Option<ReadyState>,
) -> Router<S> {
    let writes = Router::new()
        .route(INVALIDATE, post(invalidate))
        .route(RECONCILE, post(reconcile))
        .route(REINDEX, post(reindex))
        .route(CROSSREFS, post(rebuild_crossrefs))
        .route(BACKFILL_LESSONS, post(backfill_lessons))
        .merge(graph_jobs::router());
    let writes = ready_routes(writes, Arc::clone(&binding), ready.clone())
        .route_layer(middleware::from_fn(admission::admit_operator));
    let status = ready_routes(Router::new().route(STATUS, get(status)), binding, ready)
        .route_layer(middleware::from_fn(admission::admit_agent_read));
    writes.merge(status)
}

fn ready_routes<S: Clone + Send + Sync + 'static>(
    router: Router<S>,
    binding: MaintenanceBinding,
    ready: Option<ReadyState>,
) -> Router<S> {
    let router = router.route_layer(middleware::from_fn_with_state(binding, bind_service));
    match ready {
        Some(ready) => router.route_layer(middleware::from_fn_with_state(ready, admit_ready)),
        None => router,
    }
}

async fn bind_service(
    State(binding): State<MaintenanceBinding>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(service) = binding.get() else {
        return not_ready().into_response();
    };
    request.extensions_mut().insert(Arc::clone(service));
    next.run(request).await
}

async fn backfill_lessons(
    Extension(service): Extension<Arc<Maintenance>>,
    Query(query): Query<ProjectQuery>,
) -> Reply {
    let project = if let Some(reference) = query.project_id.as_deref() {
        match Uuid::parse_str(reference) {
            Ok(id) if id.hyphenated().encode_lower(&mut Uuid::encode_buffer()) == reference => {
                Some(id)
            }
            _ => {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": "project_id must be a canonical UUID"})),
                ));
            }
        }
    } else {
        None
    };
    match service.backfill_unscoped_lessons(project).await {
        Ok(stamped) => Ok(Json(json!({"stamped": stamped}))),
        Err(StoreError::NotFound) => Err((
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Project not found"})),
        )),
        Err(_) => {
            tracing::warn!("Review lesson backfill failed");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": "Review lesson backfill failed"})),
            ))
        }
    }
}

async fn reconcile(
    Extension(service): Extension<Arc<Maintenance>>,
    Query(query): Query<ReconcileQuery>,
) -> Reply {
    let dry_run = query_flag("dry_run", query.dry_run.as_deref())?;
    service
        .reconcile(dry_run)
        .await
        .map(Json)
        .map_err(|error| failure("Memory reconciliation failed", error))
}

async fn reindex(
    Extension(service): Extension<Arc<Maintenance>>,
    Query(query): Query<ProjectQuery>,
) -> Reply {
    if !service.store.settings().reindex_configured() {
        return Ok(Json(super::reindex::unconfigured()));
    }
    let project = if let Some(project) = query.project_id.as_deref() {
        Some(
            service
                .project(project)
                .await
                .map_err(|error| failure("Embedding reindex failed", error))?,
        )
    } else {
        None
    };
    Ok(Json(service.reindex(project).await))
}

async fn rebuild_crossrefs(
    Extension(service): Extension<Arc<Maintenance>>,
    Query(query): Query<ProjectQuery>,
) -> Reply {
    if let Some(project) = query.project_id.as_deref() {
        uuid::Uuid::parse_str(project)
            .map_err(|_| failure("Cross-reference rebuild failed", absent_project(project)))?;
    }
    service
        .rebuild_crossrefs(query.project_id.as_deref(), None)
        .await
        .map(Json)
        .map_err(|error| failure("Cross-reference rebuild failed", error))
}

async fn invalidate(
    Extension(service): Extension<Arc<Maintenance>>,
    Query(query): Query<ProjectQuery>,
) -> Reply {
    let project = match query.project_id.as_deref() {
        Some(reference) => match service.existing_project(reference).await {
            Ok(Some(project)) => Some(project),
            Ok(None) => return Ok(Json(service.absent_invalidation())),
            Err(error) => return Err(failure("Memory index clear failed", error)),
        },
        None => None,
    };
    service
        .invalidate(project)
        .await
        .map(Json)
        .map_err(|error| match error {
            InvalidateError::Store(error) => failure("Memory index clear failed", error),
            InvalidateError::Prompt(PromptError::Syntax { path }) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": {"message": "Unsupported prompt template syntax", "path": path}})),
            ),
            InvalidateError::Prompt(_) => {
                tracing::warn!("Knowledge graph prompt preflight failed");
                (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"detail": "Knowledge graph prompt preflight failed"})))
            }
        })
}

async fn status(
    Extension(service): Extension<Arc<Maintenance>>,
    Query(query): Query<StatusQuery>,
) -> Response {
    let snapshot = service.jobs.snapshot();
    if let Some(id) = query.job_id.filter(|id| !id.is_empty())
        && snapshot["job_id"].as_str() != Some(&id)
    {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("Rebuild job not found: {id}")})),
        )
            .into_response();
    }
    Json(snapshot).into_response()
}

/// A boolean query parameter as Python reads it, false when absent.
pub(super) fn query_flag(
    name: &str,
    input: Option<&str>,
) -> Result<bool, (StatusCode, Json<Value>)> {
    match input.map(str::to_ascii_lowercase).as_deref() {
        None | Some("0" | "false" | "f" | "no" | "n" | "off") => Ok(false),
        Some("1" | "true" | "t" | "yes" | "y" | "on") => Ok(true),
        _ => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "detail": [{
                    "type": "bool_parsing", "loc": ["query", name],
                    "msg": "Input should be a valid boolean, unable to interpret input",
                    "input": input,
                }],
            })),
        )),
    }
}

fn failure(public: &'static str, error: StoreError) -> (StatusCode, Json<Value>) {
    let detail = match error {
        StoreError::Rejected(message) => message,
        _ => {
            tracing::warn!("{public}");
            public.to_owned()
        }
    };
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"detail": detail})),
    )
}
