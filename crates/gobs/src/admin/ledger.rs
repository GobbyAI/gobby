use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Response, StatusCode};
use gobby_core::admission::{self, Admission, Caller};
use gobby_core::domain_error::http::{parts_with, python};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::grant::TARGET_PROJECT_HEADER;
use gobby_core::postgres_pool::Pool;
use serde_json::json;
use uuid::Uuid;

use super::query::{Checks, Pairs};
use super::{internal, reply};
use crate::usage_ledger::{self, LedgerError};

pub(super) async fn serve(pool: Option<&Pool>, parts: &Parts, pairs: &Pairs) -> Response<Body> {
    let mut checks = Checks::default();
    let limit = checks
        .int(pairs, "limit", Some(200), i64::MIN, i64::MAX)
        .unwrap_or(200);
    if let Some(refusal) = checks.refusal() {
        return refusal;
    }
    let project = match admission::of(parts) {
        Admission::Admitted(Caller::BrowserConfined(caller)) => Some(caller.project_id.as_bytes()),
        Admission::Admitted(Caller::Agent(caller)) => Some(caller.project_id.as_bytes()),
        Admission::Admitted(
            Caller::ApiKey { .. } | Caller::Browser { .. } | Caller::BreakGlass,
        ) => parts
            .headers
            .get(TARGET_PROJECT_HEADER)
            .map(|value| value.as_bytes()),
        _ => {
            return detail(
                DomainErrorClass::Forbidden,
                "A verified caller is required to read the usage ledger",
            );
        }
    };
    let Ok(project) = project.map(Uuid::try_parse_ascii).transpose() else {
        return detail(DomainErrorClass::Forbidden, "Invalid calling project");
    };
    let Some(pool) = pool else {
        return reply(python::hub_unavailable());
    };
    let Ok(client) = pool.get().await else {
        return internal();
    };
    match usage_ledger::page(
        &client,
        project,
        pairs.get("session_id").map(String::as_str),
        pairs.get("task_id").map(String::as_str),
        pairs.get("cursor").map(String::as_str),
        limit,
    )
    .await
    {
        Ok(page) => reply((StatusCode::OK, page)),
        Err(LedgerError::Invalid(message)) => detail(DomainErrorClass::Validation, message),
        Err(LedgerError::Forbidden(message)) => detail(DomainErrorClass::Forbidden, message),
        Err(LedgerError::Query(error)) => {
            reply(python::internal_500(&DomainError::internal(error)))
        }
    }
}

fn detail(class: DomainErrorClass, message: impl Into<String>) -> Response<Body> {
    reply(parts_with(
        &DomainError::new(class, message),
        |error| json!({"detail": error.message()}),
    ))
}
