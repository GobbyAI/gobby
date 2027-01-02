use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Request};
use axum::http::HeaderMap;
use axum::http::StatusCode as Status;
use axum::http::request::Parts;
use chrono::Utc;
use gobby_core::domain_error::{DomainError, DomainErrorClass as Class, http};
use gobby_core::postgres_pool::Pool;
use gobby_core::project::PERSONAL_PROJECT_ID;
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use tokio_postgres::Client;
use uuid::Uuid;

use crate::admission::ManualAdmission;
use crate::family::CronFamily;
use crate::jobs::{FUTURE_SCHEDULE_REQUIRED, Jobs, storage_error};
use crate::scheduler::RECONCILIATION_PENDING;
use crate::service::{CreateJob, project_exists};

use super::{Rejection, Reply, coded, detail, domain, legacy_bool_word, not_found, validation};

pub(super) async fn body_object(body: Body) -> Reply<Map<String, Value>> {
    let bytes = Bytes::from_request(Request::new(body), &())
        .await
        .map_err(|error| detail(error.status(), "Invalid cron request body"))?;
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(mut body)) => {
            if let Some(value) = body.get_mut("interval_seconds")
                && let Some(interval) = legacy_interval(value)
            {
                *value = json!(interval);
            }
            if let Some(value) = body.get_mut("enabled")
                && let Some(enabled) = legacy_enabled(value)
            {
                *value = json!(enabled);
            }
            Ok(body)
        }
        _ => Err(detail(
            Status::UNPROCESSABLE_ENTITY,
            "Invalid cron request body",
        )),
    }
}

fn legacy_interval(value: &Value) -> Option<i32> {
    match value {
        Value::Bool(value) => Some(i32::from(*value)),
        Value::Number(value) => {
            let value = value.as_f64()?;
            (value.fract() == 0.0 && (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value))
                .then_some(value as i32)
        }
        Value::String(value) => {
            let value = value.trim();
            let integer = match value.split_once('.') {
                Some((integer, fraction))
                    if !fraction.is_empty() && fraction.bytes().all(|digit| digit == b'0') =>
                {
                    integer
                }
                _ => value,
            };
            integer.parse().ok()
        }
        _ => None,
    }
}

fn legacy_enabled(value: &Value) -> Option<bool> {
    match value {
        Value::String(value) => legacy_bool_word(value),
        Value::Number(value) => match value.as_f64()? {
            1.0 => Some(true),
            0.0 => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub(super) async fn create(
    pool: &Pool,
    scope: Option<Uuid>,
    body: &Map<String, Value>,
    parts: &Parts,
    operator: bool,
) -> Reply {
    validate_fields(body, true, operator)?;
    let schedule = body
        .get("schedule_type")
        .and_then(Value::as_str)
        .unwrap_or("cron");
    let required = match schedule {
        "interval" => "interval_seconds",
        "once" => "run_at",
        _ => "cron_expr",
    };
    if body.get(required).is_none_or(|value| {
        value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty())
    }) {
        return Err(validation(
            "value_error",
            json!(["body"]),
            format!("Value error, {required} is required when schedule_type='{schedule}'"),
            json!(body),
            Some(json!({"error": {}})),
        ));
    }
    let db = pool
        .get()
        .await
        .map_err(|_| http::python::hub_unavailable())?;
    let project_ref = match body.get("project_id").and_then(Value::as_str) {
        Some(project) if !project.is_empty() => Cow::Borrowed(project),
        _ if operator => Cow::Borrowed(PERSONAL_PROJECT_ID),
        _ => match session_header_project(&parts.headers, &db)
            .await
            .map_err(domain)?
        {
            Some(project) => Cow::Owned(project.to_string()),
            None => Cow::Borrowed(
                parts
                    .extensions
                    .get::<ProjectContext>()
                    .map(|ctx| ctx.0.as_str())
                    .or_else(|| {
                        parts
                            .headers
                            .get("x-gobby-project-id")
                            .and_then(|value| value.to_str().ok())
                            .filter(|value| !value.is_empty())
                    })
                    .unwrap_or(PERSONAL_PROJECT_ID),
            ),
        },
    };
    let missing = || {
        detail(
            Status::NOT_FOUND,
            format!("Project not found: {project_ref}"),
        )
    };
    let project = if operator {
        operator_project(&db, &project_ref)
            .await
            .map_err(domain)?
            .ok_or_else(missing)?
    } else {
        Uuid::parse_str(&project_ref).map_err(|_| missing())?
    };
    if scope.is_some_and(|scope| scope != project)
        || !project_exists(&db, project).await.map_err(domain)?
    {
        return Err(missing());
    }
    let input: CreateJob = serde_json::from_value(json!(body))
        .map_err(|_| detail(Status::UNPROCESSABLE_ENTITY, "Invalid cron job definition"))?;
    let input = if operator {
        input.into_operator_job(project)
    } else {
        input.into_new(project)
    }
    .map_err(domain)?;
    drop(db);
    let job = Jobs::create(pool, input, Utc::now())
        .await
        .map_err(|error| match error.class() {
            Class::Validation
                if error
                    .detail()
                    .is_some_and(|detail| detail["field"] == "cron_expr") =>
            {
                if operator {
                    return detail(Status::BAD_REQUEST, "Invalid cron schedule");
                }
                let expr = body["cron_expr"].as_str().unwrap_or_default();
                detail(
                    Status::BAD_REQUEST,
                    format!("Invalid cron expression: '{expr}'"),
                )
            }
            Class::Conflict if !crate::write::is_stale(&error) => {
                detail(Status::INTERNAL_SERVER_ERROR, "Internal server error")
            }
            Class::Missing => missing(),
            Class::Validation if error.message() == FUTURE_SCHEDULE_REQUIRED => detail(
                Status::BAD_REQUEST,
                "enabled cron job requires a valid future schedule",
            ),
            _ => domain(error),
        })?;
    super::written_job_reply(pool, job).await
}

async fn operator_project(db: &Client, selector: &str) -> Result<Option<Uuid>, DomainError> {
    if let Ok(id) = Uuid::parse_str(selector) {
        return Ok(Some(id));
    }
    let row = db
        .query_opt("SELECT id FROM projects WHERE name = $1", &[&selector])
        .await
        .map_err(DomainError::internal)?;
    row.map(|row| row.try_get(0))
        .transpose()
        .map_err(DomainError::internal)
}

async fn session_header_project(
    headers: &HeaderMap,
    db: &Client,
) -> Result<Option<Uuid>, DomainError> {
    let Some(session) = headers
        .get("x-gobby-session-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| Uuid::parse_str(value).ok())
    else {
        return Ok(None);
    };
    db.query_opt("SELECT project_id FROM sessions WHERE id = $1", &[&session])
        .await
        .map_err(storage_error)?
        .map(|row| row.try_get(0))
        .transpose()
        .map(Option::flatten)
        .map_err(storage_error)
}

/// Project chosen by the native caller's project context.
#[derive(Clone)]
pub struct ProjectContext(pub String);

pub(super) fn patch_fields(mut fields: Map<String, Value>) -> Reply<Map<String, Value>> {
    validate_fields(&fields, false, false)?;
    fields.retain(|field, _| is_patch_field(field));
    if fields.is_empty() {
        return Err(detail(Status::BAD_REQUEST, "No fields to update"));
    }
    Ok(fields)
}

fn is_patch_field(field: &str) -> bool {
    matches!(
        field,
        "name"
            | "display_name"
            | "description"
            | "schedule_type"
            | "cron_expr"
            | "interval_seconds"
            | "run_at"
            | "timezone"
            | "action_type"
            | "action_config"
            | "enabled"
    )
}

fn validate_fields(fields: &Map<String, Value>, create: bool, operator: bool) -> Reply<()> {
    if create {
        for field in ["name", "action_type"] {
            if !fields.contains_key(field) {
                return Err(validation(
                    "missing",
                    json!(["body", field]),
                    "Field required",
                    json!(fields),
                    None,
                ));
            }
        }
    }
    for (field, value) in fields {
        let nullable = matches!(
            field.as_str(),
            "display_name" | "description" | "cron_expr" | "interval_seconds" | "run_at"
        ) || create && matches!(field.as_str(), "project_id" | "timezone");
        if value.is_null() && nullable {
            continue;
        }
        let loc = || json!(["body", field]);
        let error = match field.as_str() {
            "action_type" | "schedule_type" => {
                if field == "action_type" && operator && value.as_str() == Some("handler") {
                    continue;
                }
                let (allowed, expected) = if field == "action_type" {
                    (
                        ["agent_spawn", "pipeline", "shell"],
                        "'agent_spawn', 'pipeline' or 'shell'",
                    )
                } else {
                    (["cron", "interval", "once"], "'cron', 'interval' or 'once'")
                };
                if value.as_str().is_some_and(|value| allowed.contains(&value)) {
                    continue;
                }
                return Err(validation(
                    "literal_error",
                    loc(),
                    format!("Input should be {expected}"),
                    value.clone(),
                    Some(json!({"expected": expected})),
                ));
            }
            "project_id" if create && !value.is_string() => {
                ("string_type", "Input should be a valid string")
            }
            "name" | "display_name" | "description" | "cron_expr" | "run_at" | "timezone"
                if !value.is_string() =>
            {
                ("string_type", "Input should be a valid string")
            }
            "interval_seconds"
                if !value
                    .as_i64()
                    .is_some_and(|value| i32::try_from(value).is_ok()) =>
            {
                ("int_type", "Input should be a valid integer")
            }
            "action_config" if !value.is_object() => {
                ("dict_type", "Input should be a valid dictionary")
            }
            "enabled" if !create && !value.is_boolean() => {
                ("bool_type", "Input should be a valid boolean")
            }
            _ => continue,
        };
        return Err(validation(error.0, loc(), error.1, value.clone(), None));
    }
    Ok(())
}

pub(super) async fn run_job(family: &CronFamily, selector: &str, id: Uuid, project: Uuid) -> Reply {
    let manual = family.manual().ok_or_else(|| {
        coded(
            Status::SERVICE_UNAVAILABLE,
            "cron_scheduler_unavailable",
            "Cron scheduler is not available",
        )
    })?;
    let outcome = manual(project, id).await.map_err(|error| {
        if error.message() == RECONCILIATION_PENDING {
            (Status::SERVICE_UNAVAILABLE, json!({"detail": {
                "code": RECONCILIATION_PENDING,
                "message": "Manual cron runs wait for this worker's cron startup reconciliation",
                "retryable": true
            }}))
        } else if error.class() == Class::Unavailable {
            super::scheduler_unavailable(&error)
        } else {
            domain(error)
        }
    })?;
    match outcome {
        ManualAdmission::Admitted(claim) => Ok(json!({"status": "success", "run": claim.run})),
        ManualAdmission::Missing => Err(not_found("job", selector)),
        ManualAdmission::Active => Err(coded(
            Status::CONFLICT,
            "cron_job_already_running",
            format!("Cron job already has an active run: {selector}"),
        )),
        ManualAdmission::AtCapacity { running, maximum } => Err(coded(
            Status::TOO_MANY_REQUESTS,
            "cron_max_concurrent_jobs",
            format!("Cron scheduler is at max concurrency ({running}/{maximum})"),
        )),
        ManualAdmission::Retired { name } => Err(coded(
            Status::TOO_MANY_REQUESTS,
            "cron_job_retired",
            format!("Cron job '{name}' targets retired automation"),
        )),
    }
}

pub(super) fn mutation_error(error: &DomainError, selector: &str, nulls: &[String]) -> Rejection {
    if crate::write::is_stale(error) {
        return super::scheduler_unavailable(error);
    }
    match error.class() {
        Class::Missing => not_found("job", selector),
        Class::Forbidden => detail(Status::FORBIDDEN, "System cron job is protected"),
        Class::Validation => {
            let field = error.detail().and_then(|detail| detail["field"].as_str());
            if let Some(field) = field.filter(|field| nulls.iter().any(|name| name == *field)) {
                return validation(
                    "value_error",
                    json!(["body", field]),
                    "The active schedule field cannot be null",
                    Value::Null,
                    None,
                );
            }
            detail(Status::BAD_REQUEST, "Invalid cron schedule")
        }
        _ => http::parts(error),
    }
}
