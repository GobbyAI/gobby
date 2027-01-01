use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{Method, Response, StatusCode, request::Parts};
use axum::routing::post;
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::domain_error::DomainErrorClass;
use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::{detail, internal_error, json_response, mutations::unavailable};
use crate::family::SessionsHost;
use crate::mutate::delete_session_row_in;
use crate::refs::{SessionReference, resolve_session_ref};
use crate::store::{RowLock, SessionSelector, session_rows};

const PATH: &str = "/api/sessions/operator/delete";

#[derive(Deserialize)]
struct DeleteRequest {
    reference: String,
}

pub(super) fn router<S: SessionsHost>() -> Router<S> {
    Router::new().route(PATH, post(delete::<S>))
}

pub(super) fn claims(parts: &Parts) -> bool {
    parts.method == Method::POST && parts.uri.path() == PATH
}

async fn delete<S: SessionsHost>(State(host): State<S>, request: Request) -> Response<Body> {
    let (parts, body) = request.into_parts();
    match admission::of(&parts) {
        Admission::Rejected(refusal) => return refusal.clone().into_response(),
        Admission::Unauthenticated => {
            return Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")).into_response();
        }
        Admission::Admitted(Caller::BreakGlass) => {}
        Admission::Admitted(Caller::ApiKey { .. })
            if host.proves_operator_session_delete(&parts).await => {}
        Admission::Admitted(_) => {
            return detail(StatusCode::FORBIDDEN, "Local operator credential required");
        }
    }

    let project = match parts.headers.get("x-gobby-project-id") {
        None => None,
        Some(value) => {
            let Some(project) = value
                .to_str()
                .ok()
                .and_then(|value| Uuid::parse_str(value).ok())
            else {
                return detail(StatusCode::BAD_REQUEST, "Invalid project ID");
            };
            Some(project)
        }
    };
    let Ok(bytes) = to_bytes(body, 16 * 1024).await else {
        return detail(StatusCode::BAD_REQUEST, "Invalid session delete request");
    };
    let Ok(DeleteRequest { reference }) = serde_json::from_slice(&bytes) else {
        return detail(StatusCode::BAD_REQUEST, "A session reference is required");
    };
    let Some(services) = host.session_services() else {
        return unavailable();
    };

    services
        .pool()
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            let Some(id) = resolve(tx, &reference, project).await? else {
                return Ok(reference_not_found());
            };
            // Lock the matched row and its stored project through deletion. Recheck the selector
            // under the lock so a concurrent project move cannot invalidate a scoped reference.
            let Some(row) =
                session_rows(tx, SessionSelector::SessionIds(&[id]), RowLock::ForUpdate)
                    .await?
                    .pop()
            else {
                return Ok(detail(
                    StatusCode::NOT_FOUND,
                    &format!("Session not found: {id}"),
                ));
            };
            if resolve(tx, &reference, project).await? != Some(row.id) {
                return Ok(reference_not_found());
            }
            Ok(
                match delete_session_row_in(tx, &row, services.sink()).await {
                    Ok(true) => json_response(StatusCode::OK, &json!({"session_id": row.id})),
                    Ok(false) => detail(
                        StatusCode::CONFLICT,
                        &format!("Failed to delete session: {id}"),
                    ),
                    Err(error) if error.class() == DomainErrorClass::Conflict => {
                        detail(StatusCode::CONFLICT, error.message())
                    }
                    Err(_) => internal_error(),
                },
            )
        })
        .await
        .unwrap_or_else(|_| internal_error())
}

async fn resolve(
    tx: &Transaction<'_>,
    reference: &str,
    project: Option<Uuid>,
) -> Result<Option<Uuid>, TransactionError> {
    if reference.is_empty() {
        let row = tx
            .query_opt(
                "SELECT id FROM sessions WHERE status = 'active' AND source != 'system'
             AND ($1::uuid IS NULL OR project_id = $1) ORDER BY updated_at DESC LIMIT 1",
                &[&project],
            )
            .await?;
        return Ok(row
            .map(|row| row.try_get(0).map_err(RowError::from))
            .transpose()?);
    }
    Ok(match resolve_session_ref(tx, reference, project).await? {
        SessionReference::Found(id) => Some(id),
        _ => None,
    })
}

fn reference_not_found() -> Response<Body> {
    json_response(
        StatusCode::NOT_FOUND,
        &json!({"detail": {"code": "session_reference_not_found"}}),
    )
}
