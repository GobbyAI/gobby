//! The HTTP boundary for the existing dream service.

use std::{
    sync::{Arc, OnceLock},
    time::SystemTime,
};

use axum::{
    Json, Router,
    extract::{Path, Request, State, rejection::JsonRejection},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{MethodFilter, on, post},
};
use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::{
    admission::{Admission, Caller, Refusal},
    route_family::BoxFut,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::dream::{
    ActiveRun, Admission as RunAdmission, DreamApplyError, DreamPlanner, DreamRun, DreamRunRequest,
    DreamServiceError, DreamStoreError, DreamSweepConfig, MemoryDreamService,
};

pub(crate) const PREFIX: &str = "/memory/dream";
const STATUS: &str = "/memory/dream/{run_id}";
const REVERT: &str = "/memory/dream/{run_id}/revert";
const INVALID_PROMPT: &str = "invalid dream prompt";
const UNAVAILABLE: &str = "memory dream coordinator is unavailable";
const LAUNCH_FAILED: &str = "Failed to launch memory dream run";

type Reply = (StatusCode, Json<Value>);
pub(crate) type DreamBinding = Arc<OnceLock<Arc<dyn DreamHttpService>>>;

pub(crate) trait DreamHttpService: Send + Sync {
    fn trigger(
        self: Arc<Self>,
        request: DreamRunRequest,
    ) -> BoxFut<'static, Result<RunAdmission, DreamServiceError>>;
    fn status(&self, id: Uuid) -> BoxFut<'_, Result<Option<DreamRun>, DreamStoreError>>;
    fn revert(&self, id: Uuid) -> BoxFut<'_, Result<Value, DreamApplyError>>;
}

impl<P: DreamPlanner + Send + 'static> DreamHttpService for MemoryDreamService<P> {
    fn trigger(
        self: Arc<Self>,
        request: DreamRunRequest,
    ) -> BoxFut<'static, Result<RunAdmission, DreamServiceError>> {
        Box::pin(async move {
            if request.project_id.is_some() {
                self.start(&request).await
            } else {
                self.start_all_due_projects(&request).await
            }
        })
    }

    fn status(&self, id: Uuid) -> BoxFut<'_, Result<Option<DreamRun>, DreamStoreError>> {
        Box::pin(MemoryDreamService::status(self, id))
    }

    fn revert(&self, id: Uuid) -> BoxFut<'_, Result<Value, DreamApplyError>> {
        Box::pin(MemoryDreamService::revert(self, id))
    }
}

pub(crate) fn router<S: Clone + Send + Sync + 'static>(state: DreamBinding) -> Router<S> {
    Router::new()
        .route(PREFIX, post(trigger))
        .route(
            STATUS,
            on(MethodFilter::GET, status)
                .head(status_method_not_allowed)
                .options(status_method_not_allowed),
        )
        .route(REVERT, post(revert))
        .route_layer(middleware::from_fn(authorize))
        .with_state(state)
}

fn run_tail(path: &str) -> Option<&str> {
    path.strip_prefix(PREFIX)?.strip_prefix('/')
}

pub(crate) fn status_request(method: &Method, path: &str) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
        && run_tail(path).is_some_and(|tail| !tail.is_empty() && !tail.contains('/'))
}

pub(crate) fn claims(method: &Method, path: &str) -> bool {
    status_request(method, path)
        || (*method == Method::POST
            && (path == PREFIX
                || run_tail(path).is_some_and(|tail| {
                    tail.split_once('/')
                        .is_some_and(|(id, action)| !id.is_empty() && action == "revert")
                })))
}

async fn authorize(request: Request, next: Next) -> Response {
    let refusal = match request.extensions().get::<Admission>() {
        Some(Admission::Rejected(refusal)) => Some(refusal.clone()),
        None | Some(Admission::Unauthenticated) => {
            Some(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")))
        }
        Some(Admission::Admitted(
            Caller::BreakGlass | Caller::ApiKey { .. } | Caller::Browser { .. },
        )) => None,
        Some(Admission::Admitted(Caller::BrowserConfined(_)))
            if status_request(request.method(), request.uri().path()) =>
        {
            None
        }
        Some(Admission::Admitted(Caller::BrowserConfined(_))) => Some(Refusal::new(
            StatusCode::FORBIDDEN,
            Some("browser_authority_refused"),
        )),
        Some(Admission::Admitted(_)) => Some(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("route_not_permitted"),
        )),
    };
    match refusal {
        Some(refusal) => refusal.into_response(),
        None => next.run(request).await,
    }
}

fn bound(state: &DreamBinding) -> Result<&Arc<dyn DreamHttpService>, Reply> {
    state
        .get()
        .ok_or_else(|| detail(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE))
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct TriggerRequest {
    dry_run: bool,
    skip_consolidation: bool,
    memory_type: Option<String>,
    project_id: Option<Uuid>,
    full_sweep: bool,
}

async fn trigger(
    State(state): State<DreamBinding>,
    input: Result<Json<TriggerRequest>, JsonRejection>,
) -> Reply {
    let service = match bound(&state) {
        Ok(service) => service,
        Err(reply) => return reply,
    };
    let input = match input {
        Ok(Json(input)) => input,
        Err(error) => {
            let status = if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            return detail(status, "Invalid memory dream options");
        }
    };
    let request = DreamRunRequest {
        project_id: input.project_id,
        dry_run: input.dry_run,
        skip_consolidation: input.skip_consolidation,
        memory_type: input.memory_type,
        full_sweep: input.full_sweep,
        ..DreamRunRequest::default()
    };
    match Arc::clone(service).trigger(request).await {
        Ok(RunAdmission::Admitted(run_id) | RunAdmission::Resumed(run_id)) => (
            StatusCode::ACCEPTED,
            Json(
                json!({ "success": true, "run_id": run_id, "status": "running", "coalesced": false }),
            ),
        ),
        Ok(RunAdmission::Coalesced(active)) => (
            StatusCode::OK,
            Json(
                json!({ "success": true, "run_id": active.run_id, "status": "running", "coalesced": true, "active": active_payload(active) }),
            ),
        ),
        Ok(RunAdmission::Conflict(active)) => (
            StatusCode::CONFLICT,
            Json(
                json!({ "success": false, "error": "a memory dream run is already active with incompatible options", "error_code": "dream_run_conflict", "conflict": active_payload(active) }),
            ),
        ),
        Err(
            error @ (DreamServiceError::Disabled
            | DreamServiceError::ConflictingScope
            | DreamServiceError::InvalidAggregateScope),
        ) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "success": false, "error": error.to_string() })),
        ),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "success": false, "status": "failed", "error": LAUNCH_FAILED })),
        ),
    }
}

fn active_payload(active: ActiveRun) -> Value {
    json!({
        "run_id": active.run_id,
        "scope": active.scope,
        "options": active.options,
        "phase": active.phase,
        "checkpoint": active.checkpoint,
    })
}

async fn status(State(state): State<DreamBinding>, Path(raw_id): Path<String>) -> Reply {
    let (service, id) = match bound_run(&state, &raw_id) {
        Ok(bound) => bound,
        Err(reply) => return reply,
    };
    match service.status(id).await {
        Ok(Some(run)) => (
            StatusCode::OK,
            Json(json!({ "success": true, "run": run_payload(run) })),
        ),
        Ok(None) => missing_run(id),
        Err(_) => detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not read memory dream run",
        ),
    }
}

async fn status_method_not_allowed() -> impl IntoResponse {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "GET")],
        Json(json!({ "detail": "Method Not Allowed" })),
    )
}

async fn revert(State(state): State<DreamBinding>, Path(raw_id): Path<String>) -> Reply {
    let (service, id) = match bound_run(&state, &raw_id) {
        Ok(bound) => bound,
        Err(reply) => return reply,
    };
    match service.revert(id).await {
        Ok(result) if result["success"] == true => (StatusCode::OK, Json(result)),
        Ok(result) => {
            let status = match result["status"].as_str() {
                Some("revert_forfeited" | "revert_failed") => StatusCode::CONFLICT,
                _ => StatusCode::NOT_FOUND,
            };
            match result["error"].as_str() {
                Some(error) => detail(status, error),
                None => missing_run(id),
            }
        }
        Err(DreamApplyError::UnknownRun(_)) => missing_run(id),
        Err(_) => detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not revert memory dream run",
        ),
    }
}

fn bound_run<'a>(
    state: &'a DreamBinding,
    raw_id: &str,
) -> Result<(&'a Arc<dyn DreamHttpService>, Uuid), Reply> {
    let service = bound(state)?;
    let id = Uuid::parse_str(raw_id)
        .map_err(|_| detail(StatusCode::NOT_FOUND, "Dream run not found"))?;
    Ok((service, id))
}

fn missing_run(id: Uuid) -> Reply {
    detail(StatusCode::NOT_FOUND, &format!("Dream run not found: {id}"))
}

fn detail(status: StatusCode, message: &str) -> Reply {
    (status, Json(json!({ "detail": message })))
}

fn run_payload(run: DreamRun) -> Value {
    let error = match (run.status.as_str(), run.error) {
        ("failed", Some(error)) if error == INVALID_PROMPT => Some(format!(
            "{INVALID_PROMPT}: {}",
            DreamSweepConfig::DEFAULT_PROMPT_KEY
        )),
        (_, error) => error,
    };
    json!({
        "id": run.id,
        "project_id": run.project_id,
        "status": run.status,
        "dry_run": run.dry_run,
        "options": run.options,
        "plan": run.plan,
        "summary": run.summary,
        "checkpoint": run.checkpoint,
        "error": error,
        "started_at": run.started_at.map(timestamp),
        "completed_at": run.completed_at.map(timestamp),
        "reverted_at": run.reverted_at.map(timestamp),
        "created_at": timestamp(run.created_at),
        "updated_at": timestamp(run.updated_at),
    })
}

fn timestamp(time: SystemTime) -> String {
    let time = DateTime::<Utc>::from(time);
    let precision = if time.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    time.to_rfc3339_opts(precision, false)
}
