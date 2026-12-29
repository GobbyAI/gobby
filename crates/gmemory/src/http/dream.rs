//! The HTTP boundary for the existing dream service.

use std::sync::{Arc, OnceLock};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{MethodFilter, on, post},
};
use gobby_core::admission::{self, Admission, Caller};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::dream::{
    Admission as RunAdmission, DreamApplyError, DreamRunRequest, DreamServiceError,
    service::{DreamBinding, DreamService, UNAVAILABLE, status_payload, trigger_payload},
};

use crate::http::{
    admission::admit_operator,
    writes::{Failure, Fields},
};
use crate::projection_repair::Gate;

pub(crate) const PREFIX: &str = "/memory/dream";
const STATUS: &str = "/memory/dream/{run_id}";
const REVERT: &str = "/memory/dream/{run_id}/revert";
type Reply = (StatusCode, Json<Value>);

pub(crate) fn router<S: Clone + Send + Sync + 'static>(
    state: DreamBinding,
    gate: Option<Arc<OnceLock<Gate>>>,
) -> Router<S> {
    let routes = Router::new()
        .route(PREFIX, post(trigger))
        .route(
            STATUS,
            on(MethodFilter::GET, status)
                .head(status_method_not_allowed)
                .options(status_method_not_allowed),
        )
        .route(REVERT, post(revert));
    let routes = match gate {
        Some(gate) => routes.route_layer(middleware::from_fn_with_state(gate, admit_recovered)),
        None => routes,
    };
    routes
        .route_layer(middleware::from_fn(authorize))
        .with_state(state)
}

async fn admit_recovered(
    State(gate): State<Arc<OnceLock<Gate>>>,
    request: Request,
    next: Next,
) -> Response {
    if gate.get().is_some_and(Gate::admits_served_dreams) {
        return next.run(request).await;
    }
    detail(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE).into_response()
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
    if status_request(request.method(), request.uri().path())
        && matches!(
            request.extensions().get::<Admission>(),
            Some(Admission::Admitted(Caller::BrowserConfined(_)))
        )
    {
        return next.run(request).await;
    }
    admit_operator(request, next).await
}

fn bound(state: &DreamBinding) -> Result<&Arc<dyn DreamService>, Reply> {
    state
        .get()
        .ok_or_else(|| detail(StatusCode::SERVICE_UNAVAILABLE, UNAVAILABLE))
}

async fn trigger(
    State(state): State<DreamBinding>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Reply, Failure> {
    let mut fields = Fields::required(&headers, &body)?;
    let dry_run = fields.defaulted("dry_run", false, Fields::boolean);
    let skip_consolidation = fields.defaulted("skip_consolidation", false, Fields::boolean);
    let memory_type = fields.optional_text("memory_type");
    let project_id = fields.optional_text("project_id");
    let full_sweep = fields.defaulted("full_sweep", false, Fields::boolean);
    fields.finish()?;

    let service = bound(&state)?;
    let project_id = project_id
        .map(|id| Uuid::parse_str(&id))
        .transpose()
        .map_err(|_| detail(StatusCode::BAD_REQUEST, "Invalid memory dream options"))?;
    let request = DreamRunRequest {
        project_id,
        dry_run,
        skip_consolidation,
        memory_type,
        full_sweep,
        ..DreamRunRequest::default()
    };
    let result = Arc::clone(service).trigger(request).await;
    let status = match &result {
        Ok(RunAdmission::Admitted(_) | RunAdmission::Resumed(_)) => StatusCode::ACCEPTED,
        Ok(RunAdmission::Coalesced(_)) => StatusCode::OK,
        Ok(RunAdmission::Conflict(_)) => StatusCode::CONFLICT,
        Err(
            DreamServiceError::Disabled
            | DreamServiceError::ConflictingScope
            | DreamServiceError::InvalidAggregateScope,
        ) => StatusCode::BAD_REQUEST,
        Err(DreamServiceError::InvalidPlannerRouting(_)) => StatusCode::SERVICE_UNAVAILABLE,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    Ok((status, Json(trigger_payload(result))))
}

async fn status(
    State(state): State<DreamBinding>,
    Path(raw_id): Path<String>,
    request: Request,
) -> Response {
    let (service, id) = match bound_run(&state, &raw_id) {
        Ok(bound) => bound,
        Err(reply) => return reply.into_response(),
    };
    let (parts, _) = request.into_parts();
    let confined = matches!(
        admission::of(&parts),
        Admission::Admitted(Caller::BrowserConfined(_))
    );
    let found = admission::scoped_get(&parts, || async {
        let Some(run) = service.status(id).await? else {
            return Ok(None);
        };
        let project = run.project_id.map(|id| id.to_string());
        if confined && (project.is_none() || run.options["aggregate"] == true) {
            return Ok(None);
        }
        Ok::<_, crate::dream::DreamStoreError>(Some((run, project)))
    })
    .await;
    match found {
        Ok(run) => (StatusCode::OK, Json(status_payload(run.into_inner(), true))).into_response(),
        Err(refusal) if refusal.status == StatusCode::NOT_FOUND => missing_run(id).into_response(),
        Err(refusal) if refusal.status == StatusCode::INTERNAL_SERVER_ERROR => detail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not read memory dream run",
        )
        .into_response(),
        Err(refusal) => refusal.into_response(),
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
) -> Result<(&'a Arc<dyn DreamService>, Uuid), Reply> {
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
