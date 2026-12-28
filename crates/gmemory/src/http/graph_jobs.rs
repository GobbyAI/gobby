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

use super::{GraphClearMode, Maintenance, jobs::Reservation, rebuild::GraphRun};
use crate::{graph::prompts::PromptError, mcp::surface::class, store::StoreError};

const REBUILD: &str = "/api/memories/graph/rebuild";
const CLEAR: &str = "/api/memories/graph/clear";

#[derive(Deserialize)]
struct RebuildQuery {
    project_id: Option<String>,
    #[serde(default)]
    background: bool,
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
    if let Some(running) = service.jobs.coalesced() {
        return (StatusCode::ACCEPTED, Json(running)).into_response();
    }
    let project = match resolve_project(&service, query.project_id.as_deref()).await {
        Ok(project) => project,
        Err(response) => return *response,
    };
    let run = match service.prepare_graph().await {
        Ok(Some(run)) => run.for_http(),
        Ok(None) => {
            return detail(
                StatusCode::BAD_REQUEST,
                "KnowledgeGraphService not initialized",
            );
        }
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
    if query.background {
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
    run: GraphRun,
    project: Option<Uuid>,
) -> Response {
    match service.run_graph(run, project, Some(&reservation)).await {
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
    let project = match resolve_project(&service, query.project_id.as_deref()).await {
        Ok(project) => project,
        Err(response) => return *response,
    };
    let Some(graph) = service.store.settings().graph_store() else {
        return detail(
            StatusCode::BAD_REQUEST,
            "KnowledgeGraphService not initialized",
        );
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

async fn resolve_project(
    service: &Maintenance,
    reference: Option<&str>,
) -> Result<Option<Uuid>, Box<Response>> {
    let Some(reference) = reference else {
        return Ok(None);
    };
    match service.project(reference).await {
        Ok(project) => Ok(Some(project)),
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

fn detail(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"detail": message}))).into_response()
}
