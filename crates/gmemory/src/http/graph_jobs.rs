use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::Query,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::{
    GraphClearMode, Maintenance,
    http::query_flag,
    jobs::Reservation,
    rebuild::{GraphRun, empty_run},
};
use crate::{graph::prompts::PromptError, mcp::surface::class, store::StoreError};

const REBUILD: &str = "/api/memories/graph/rebuild";
const CLEAR: &str = "/api/memories/graph/clear";

#[derive(Deserialize)]
struct RebuildQuery {
    project_id: Option<String>,
    background: Option<String>,
}

#[derive(Deserialize)]
struct ClearQuery {
    project_id: Option<String>,
}

pub(super) fn claims(path: &str) -> bool {
    matches!(path, REBUILD | CLEAR)
}

pub(super) fn router<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(REBUILD, post(rebuild))
        .route(CLEAR, post(clear))
}

async fn rebuild(
    Extension(service): Extension<Arc<Maintenance>>,
    Query(query): Query<RebuildQuery>,
) -> Response {
    let background = match query_flag("background", query.background.as_deref()) {
        Ok(background) => background,
        Err(refusal) => return refusal.into_response(),
    };
    if let Some(running) = service.jobs.coalesced() {
        return (StatusCode::ACCEPTED, Json(running)).into_response();
    }
    let project = match resolve_project(&service, query.project_id.as_deref()).await {
        Ok(Lookup::All) => None,
        Ok(Lookup::Found(project)) => Some(project),
        Ok(Lookup::Absent) => return detail(StatusCode::NOT_FOUND, "Project not found"),
        Err(response) => return *response,
    };
    if service.store.settings().graph_store().is_none() {
        return uninitialized();
    }
    // Python loads the prompts per memory, so a rebuild without memories needs none.
    let prepared = match service.has_graph_memories(project, false).await {
        Ok(true) => match service.prepare_graph().await {
            Ok(None) => return uninitialized(),
            prepared => prepared,
        },
        Ok(false) => Ok(None),
        Err(error) => {
            tracing::warn!(
                error_class = class(&error),
                "Knowledge graph rebuild failed"
            );
            return detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Knowledge graph rebuild failed",
            );
        }
    };
    let run = match prepared {
        Ok(run) => run.map(GraphRun::for_http),
        Err(PromptError::Syntax { path }) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "detail": { "message": "Unsupported prompt template syntax", "path": path }
                })),
            )
                .into_response();
        }
        Err(_) => {
            tracing::warn!("Knowledge graph prompt preflight failed");
            return detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Knowledge graph prompt preflight failed",
            );
        }
    };
    let reservation = loop {
        if let Some(reservation) = service.jobs.reserve(project) {
            break reservation.start();
        }
        if let Some(running) = service.jobs.coalesced() {
            return (StatusCode::ACCEPTED, Json(running)).into_response();
        }
    };
    if background {
        let mut snapshot = service.jobs.snapshot();
        snapshot["started"] = json!(true);
        tokio::spawn(gobby_core::postgres_pool::FenceCapture::carry(async move {
            execute(service, reservation, run, project).await
        }));
        return (StatusCode::ACCEPTED, Json(snapshot)).into_response();
    }
    execute(service, reservation, run, project).await
}

async fn execute(
    service: Arc<Maintenance>,
    reservation: Reservation,
    run: Option<GraphRun>,
    project: Option<Uuid>,
) -> Response {
    let result = match run {
        Some(run) => service.run_graph(run, project, Some(&reservation)).await,
        None => Ok(empty_run(Some(&reservation))),
    };
    match result {
        Ok(result) => {
            reservation.finish(Some(result.clone()));
            Json(result).into_response()
        }
        Err(error) => {
            tracing::warn!(
                error_class = class(&error),
                "Knowledge graph rebuild failed"
            );
            reservation.fail("Knowledge graph rebuild failed");
            detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Knowledge graph rebuild failed",
            )
        }
    }
}

async fn clear(
    Extension(service): Extension<Arc<Maintenance>>,
    Query(query): Query<ClearQuery>,
) -> Response {
    let lookup = match resolve_project(&service, query.project_id.as_deref()).await {
        Ok(lookup) => lookup,
        Err(response) => return *response,
    };
    let Some(graph) = service.store.settings().graph_store() else {
        return uninitialized();
    };
    let project = match lookup {
        Lookup::All => None,
        Lookup::Found(project) => Some(project),
        // Python's report for a project that does not exist: there is nothing to clear.
        Lookup::Absent => {
            return Json(json!({
                "success": true, "memories_marked_pending": 0,
                "memories_deleted": 0, "entities_deleted": 0,
            }))
            .into_response();
        }
    };
    let result = match graph.resolve(&service.context).await {
        Ok(graph) => {
            service
                .clear_graph_exclusive(graph, project, GraphClearMode::Strict)
                .await
        }
        Err(error) => Err(error),
    };
    match result {
        Ok((Some(mut report), pending)) => {
            report["success"] = json!(true);
            report["memories_marked_pending"] = json!(pending);
            Json(report).into_response()
        }
        _ => {
            tracing::warn!("Knowledge graph clear failed");
            detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Knowledge graph clear failed",
            )
        }
    }
}

/// The project a request names.
enum Lookup {
    All,
    Found(Uuid),
    Absent,
}

async fn resolve_project(
    service: &Maintenance,
    reference: Option<&str>,
) -> Result<Lookup, Box<Response>> {
    let Some(reference) = reference else {
        return Ok(Lookup::All);
    };
    match service.existing_project(reference).await {
        Ok(project) => Ok(project.map_or(Lookup::Absent, Lookup::Found)),
        Err(StoreError::NotFound | StoreError::Rejected(_)) => {
            Err(Box::new(detail(StatusCode::NOT_FOUND, "Project not found")))
        }
        Err(error) => {
            tracing::warn!(
                error_class = class(&error),
                "Knowledge graph project lookup failed"
            );
            Err(Box::new(detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Project lookup failed",
            )))
        }
    }
}

fn uninitialized() -> Response {
    detail(
        StatusCode::BAD_REQUEST,
        "KnowledgeGraphService not initialized",
    )
}

fn detail(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"detail": message}))).into_response()
}
