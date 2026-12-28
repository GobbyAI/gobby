use std::sync::{Arc, OnceLock};

use axum::{
    Json, Router,
    extract::{Query, Request, State},
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{InvalidateError, Maintenance, MaintenanceBinding};
use crate::{
    graph::prompts::PromptError,
    http::{ReadyState, admission, admit_ready, not_ready},
    store::StoreError,
};

type Reply = Result<Json<Value>, (StatusCode, Json<Value>)>;
const INVALIDATE: &str = "/api/memories/invalidate";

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

pub(super) fn router(service: Arc<Maintenance>) -> Router {
    let invalidate = invalidate_router(Arc::new(OnceLock::from(Arc::clone(&service))), None);
    Router::new()
        .route("/api/memories/reconcile", post(reconcile))
        .route("/api/memories/embeddings/reindex", post(reindex))
        .route("/api/memories/crossrefs/rebuild", post(rebuild_crossrefs))
        .route_layer(middleware::from_fn(admission::admit_operator))
        // Status reads the job as every caller sees it, as Python serves it, behind
        // Python's caller gate, which also admits an agent.
        .merge(
            Router::new()
                .route("/api/memories/graph/rebuild/status", get(status))
                .route_layer(middleware::from_fn(admission::admit_agent_read)),
        )
        .with_state(service)
        .merge(invalidate)
}

pub(crate) fn invalidate_claims(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == INVALIDATE
}

pub(crate) fn invalidate_router<S: Clone + Send + Sync + 'static>(
    binding: MaintenanceBinding,
    ready: Option<ReadyState>,
) -> Router<S> {
    let route = Router::new()
        .route(INVALIDATE, post(invalidate))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&binding),
            admit_maintenance_ready,
        ));
    let route = if let Some(ready) = ready {
        route.route_layer(middleware::from_fn_with_state(ready, admit_ready))
    } else {
        route
    };
    route
        .route_layer(middleware::from_fn(admission::admit_operator))
        .with_state(binding)
}

async fn admit_maintenance_ready(
    State(binding): State<MaintenanceBinding>,
    request: Request,
    next: Next,
) -> Response {
    if binding.get().is_none() {
        return not_ready().into_response();
    }
    next.run(request).await
}

async fn reconcile(
    State(service): State<Arc<Maintenance>>,
    Query(query): Query<ReconcileQuery>,
) -> Reply {
    let dry_run = match query
        .dry_run
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None | Some("0" | "false" | "f" | "no" | "n" | "off") => false,
        Some("1" | "true" | "t" | "yes" | "y" | "on") => true,
        _ => {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "detail": [{
                        "type": "bool_parsing", "loc": ["query", "dry_run"],
                        "msg": "Input should be a valid boolean, unable to interpret input",
                        "input": query.dry_run,
                    }],
                })),
            ));
        }
    };
    service
        .reconcile(dry_run)
        .await
        .map(Json)
        .map_err(|error| failure("Memory reconciliation failed", error))
}

async fn reindex(
    State(service): State<Arc<Maintenance>>,
    Query(query): Query<ProjectQuery>,
) -> Reply {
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
    State(service): State<Arc<Maintenance>>,
    Query(query): Query<ProjectQuery>,
) -> Reply {
    if let Some(project) = query.project_id.as_deref() {
        service
            .project(project)
            .await
            .map_err(|error| failure("Cross-reference rebuild failed", error))?;
    }
    service
        .rebuild_crossrefs(query.project_id.as_deref(), None)
        .await
        .map(Json)
        .map_err(|error| failure("Cross-reference rebuild failed", error))
}

async fn invalidate(
    State(binding): State<MaintenanceBinding>,
    Query(query): Query<ProjectQuery>,
) -> Reply {
    let service = binding.get().ok_or_else(not_ready)?;
    let project = if let Some(project) = query.project_id.as_deref() {
        Some(
            service
                .project(project)
                .await
                .map_err(|error| failure("Memory index clear failed", error))?,
        )
    } else {
        None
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
    State(service): State<Arc<Maintenance>>,
    Query(query): Query<StatusQuery>,
) -> Reply {
    let snapshot = service.jobs.snapshot();
    if let Some(id) = query.job_id.filter(|id| !id.is_empty())
        && snapshot["job_id"].as_str() != Some(&id)
    {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("Rebuild job not found: {id}")})),
        ));
    }
    Ok(Json(snapshot))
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
