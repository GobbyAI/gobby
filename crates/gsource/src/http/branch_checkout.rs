//! HTTP body and response handling for the native checkout claim.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::StatusCode;
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use uuid::Uuid;

use super::commits::{ref_repr, valid_ref};

type Answer = (StatusCode, Value);

pub(super) async fn read_branch(body: Body) -> Result<String, Answer> {
    let invalid_body = || {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": "Invalid branch checkout request body"}),
        )
    };
    let bytes = to_bytes(body, 16 * 1024)
        .await
        .map_err(|_| invalid_body())?;
    let mut payload: HashMap<String, String> =
        serde_json::from_slice(&bytes).map_err(|_| invalid_body())?;
    let branch = payload.remove("branch_name").unwrap_or_default();
    if !valid_ref(&branch) {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({"detail": format!("Invalid git ref for branch_name: {}", ref_repr(&branch))}),
        ));
    }
    Ok(branch)
}

pub(super) fn missing_repository() -> Answer {
    (
        StatusCode::BAD_REQUEST,
        json!({"detail": "No repository path for project"}),
    )
}

#[cfg(unix)]
pub(super) async fn switch(
    pool: &Arc<Pool>,
    machine: Uuid,
    project: Uuid,
    root: &Path,
    branch: &str,
) -> Answer {
    use crate::merge::branch_checkout::{self, SwitchError, SwitchOutcome};

    match branch_checkout::switch(Arc::clone(pool), machine, project, root, branch).await {
        Ok(SwitchOutcome::Switched) => (
            StatusCode::OK,
            json!({"success": true, "current_branch": branch, "repo_path": root}),
        ),
        Ok(SwitchOutcome::Missing) => (
            StatusCode::NOT_FOUND,
            json!({"detail": format!("Local branch not found: {branch}")}),
        ),
        Ok(SwitchOutcome::Conflict(detail)) => (StatusCode::CONFLICT, json!({"detail": detail})),
        Err(SwitchError::Authority) => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "Checkout authority unavailable", "error_code": "checkout_authority_unavailable"}),
        ),
        Err(SwitchError::Refused) => execution_unavailable(),
        Err(SwitchError::TimedOut) => (
            StatusCode::GATEWAY_TIMEOUT,
            json!({"detail": "Branch checkout timed out"}),
        ),
        Err(SwitchError::Unsettled) => (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"detail": "Branch checkout outcome could not be confirmed", "error_code": "checkout_unsettled"}),
        ),
    }
}

#[cfg(not(unix))]
pub(super) async fn switch(
    _pool: &Arc<Pool>,
    _machine: Uuid,
    _project: Uuid,
    _root: &Path,
    _branch: &str,
) -> Answer {
    execution_unavailable()
}

fn execution_unavailable() -> Answer {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": "Branch checkout unavailable", "error_code": "git_execution_unavailable"}),
    )
}
