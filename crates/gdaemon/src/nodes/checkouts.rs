//! Dormant hub-side checkout registration.

use std::path::Path;

use axum::Json;
use axum::body::Body;
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use gobby_core::admission::{self, Admission, Caller};
use gobby_core::postgres_pool::Pool;
use gobby_projects::projects::{CheckoutMutationError, register_admitted_checkout};
use serde_json::json;
use uuid::Uuid;

use super::hub_ingress::read_checkout;
use crate::node_commands::CheckoutResult;

/// Hub-only handler. The front door binds admission and captures all client
/// machine header values before stripping and stamping identity headers.
pub async fn serve(
    request: Request<Body>,
    hub_machine: &str,
    pool: Option<&Pool>,
    max_request_bytes: usize,
    client_machine_headers: &[HeaderValue],
) -> Response {
    let (parts, body) = request.into_parts();
    let Admission::Admitted(Caller::ApiKey { machine_id, .. }) = admission::of(&parts) else {
        return detail(StatusCode::FORBIDDEN, "node_identity_required");
    };
    // The API key resolver reads this value from machines.id (UUID).
    let Ok(machine) = Uuid::parse_str(machine_id) else {
        return detail(StatusCode::FORBIDDEN, "node_identity_required");
    };
    if machine_id == hub_machine {
        return detail(StatusCode::FORBIDDEN, "machine_is_local");
    }
    let machine_header_agrees = match client_machine_headers {
        [] => true,
        [value] => value.to_str().ok() == Some(machine_id.as_str()),
        _ => false,
    };
    if !machine_header_agrees {
        return detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
    }
    let checkout = match read_checkout(body, max_request_bytes).await {
        Ok(checkout) => checkout,
        Err((status, code)) => return detail(status, code),
    };
    let Ok(project) = Uuid::parse_str(&checkout.project_id) else {
        return detail(StatusCode::NOT_FOUND, "project_not_found");
    };
    let Some(pool) = pool else {
        return internal_error();
    };
    let root_path = checkout.root_path;
    match register_admitted_checkout(pool, machine, project, &root_path).await {
        Ok(created) => Json(CheckoutResult { root_path, created }).into_response(),
        Err(error) => checkout_refusal(pool, project, &root_path, error).await,
    }
}

async fn checkout_refusal(
    pool: &Pool,
    project: Uuid,
    root: &str,
    error: CheckoutMutationError,
) -> Response {
    use CheckoutMutationError::{Conflict, InvalidRoot, ProjectNotFound};

    // The registration service can reject these inputs before looking up the
    // project. The node contract reports a missing or deleted project first.
    if matches!(
        error,
        InvalidRoot(_) | Conflict("CheckoutSentinelRejectedError", _)
    ) {
        match project_deleted(pool, project).await {
            Ok(None) => return detail(StatusCode::NOT_FOUND, "project_not_found"),
            Ok(Some(true)) => return detail(StatusCode::CONFLICT, "project_deleted"),
            Ok(Some(false)) => {}
            Err(_) => return internal_error(),
        }
        if !Path::new(root).is_absolute() {
            return detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
        }
    }
    let (status, code) = match error {
        ProjectNotFound => (StatusCode::NOT_FOUND, "project_not_found"),
        InvalidRoot(_) => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_body"),
        Conflict("SoftDeletedProjectRejectedError", _) => (StatusCode::CONFLICT, "project_deleted"),
        Conflict("CheckoutConflictError", _) => (StatusCode::CONFLICT, "checkout_conflict"),
        Conflict("CheckoutRootTakenError", _) => (StatusCode::CONFLICT, "checkout_root_taken"),
        Conflict("CheckoutSentinelRejectedError" | "OverlayRegistrationRejectedError", _) => {
            (StatusCode::UNPROCESSABLE_ENTITY, "checkout_rejected")
        }
        _ => return internal_error(),
    };
    detail(status, code)
}

async fn project_deleted(pool: &Pool, project: Uuid) -> anyhow::Result<Option<bool>> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT deleted_at IS NOT NULL FROM projects WHERE id = $1",
            &[&project],
        )
        .await?;
    Ok(row.map(|row| row.try_get(0)).transpose()?)
}

fn detail(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({"detail": code}))).into_response()
}

fn internal_error() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
}
