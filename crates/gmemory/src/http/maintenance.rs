use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post},
};
use gobby_core::admission::Admission;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{InvalidateError, Maintenance};
use crate::{graph::prompts::PromptError, http::admission::confined, store::StoreError};

type Reply = Result<Json<Value>, (StatusCode, Json<Value>)>;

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
    Router::new()
        .route("/api/memories/reconcile", post(reconcile))
        .route("/api/memories/embeddings/reindex", post(reindex))
        .route("/api/memories/crossrefs/rebuild", post(rebuild_crossrefs))
        .route("/api/memories/invalidate", post(invalidate))
        .route("/api/memories/graph/rebuild/status", get(status))
        .with_state(service)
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
    State(service): State<Arc<Maintenance>>,
    Query(query): Query<ProjectQuery>,
) -> Reply {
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
            InvalidateError::Prompt(error) => {
                log::warn!("Knowledge graph prompt preflight failed: {error}");
                (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"detail": "Knowledge graph prompt preflight failed"})))
            }
        })
}

async fn status(
    State(service): State<Arc<Maintenance>>,
    admission: Option<Extension<Admission>>,
    Query(query): Query<StatusQuery>,
) -> Reply {
    let snapshot = service.jobs.snapshot();
    // A confined caller sees the idle state and its own project's job, never another
    // project's or an all-project job, whether or not it names the job.
    let job_project = snapshot["project_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok());
    if let Some(project) = confined(admission)
        && snapshot["status"] != "idle"
        && job_project.is_none_or(|job| Uuid::parse_str(&project).ok() != Some(job))
    {
        return Err((StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))));
    }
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

fn failure(public: &str, error: StoreError) -> (StatusCode, Json<Value>) {
    let detail = match error {
        StoreError::Rejected(message) => message,
        error => {
            log::warn!("{public}: {error}");
            public.to_owned()
        }
    };
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"detail": detail})),
    )
}
