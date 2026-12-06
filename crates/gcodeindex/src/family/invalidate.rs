use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use gobby_code::index::indexer::MACHINE_SELECTOR_DELETES;
use gobby_code::node::hub::family_invalidate::{self, Selection};
use gobby_core::admission::{self, json_media_type, json_text};
use gobby_core::domain_error::{DomainError, DomainErrorClass, http};
use gobby_core::family::FamilyContext;
use gobby_core::grant::deployment_token;
use gobby_core::postgres_pool::{PoolError, Transaction, TransactionError};
use serde_json::{Value, json};

use super::search::{active_flag, read_hub_identity};
use super::{detail, grant_project};

/// How long the delete waits for gcode's project lock, polling every
/// [`LOCK_POLL`]; the CLI's maintenance policy waits the same.
const LOCK_WAIT: Duration = Duration::from_millis(150);
const LOCK_POLL: Duration = Duration::from_millis(25);

pub(super) async fn serve(context: &FamilyContext, request: Request) -> Response {
    match run(context, request).await {
        Ok(body) => Json(body).into_response(),
        Err(response) => *response,
    }
}

async fn run(context: &FamilyContext, request: Request) -> Result<Value, Box<Response>> {
    let (parts, body) = request.into_parts();
    let request = Request::from_parts(parts.clone(), body);
    let named = invalidation_project(request_body(request).await?)?;

    let pool = context.serve_pool().ok_or_else(indexer_unavailable)?;
    let active = gobby_runtime::config::active_state(&pool, &deployment_token(context.home()))
        .await
        .map_err(|error| {
            if error.is::<PoolError>() {
                hub_unavailable()
            } else {
                internal("read published configuration")
            }
        })?
        .ok_or_else(indexer_unavailable)?;
    if !active_flag(&active.document.active_values, "code_index.enabled").map_err(internal)? {
        return Err(indexer_unavailable());
    }
    let project_id = grant_project(admission::of(&parts), Some(named))?
        .filter(|project| !project.is_empty())
        .ok_or_else(|| detail(StatusCode::BAD_REQUEST, "project_id is required"))?;

    let home = context.home().to_path_buf();
    let (project_id, selection) = tokio::task::spawn_blocking(move || {
        let (machine_id, database_url) = read_hub_identity(&home)
            .map_err(|operation| DomainError::new(DomainErrorClass::Internal, operation))?;
        let selection = family_invalidate::selection(&database_url, &machine_id, &project_id)?;
        Ok::<_, DomainError>((project_id, selection))
    })
    .await
    .map_err(|_| internal("join invalidate worker"))?
    .map_err(|error| match error.class() {
        DomainErrorClass::Unavailable => hub_unavailable(),
        _ => internal(error.message()),
    })?;

    // The delete runs on the serve pool, so the request's write fence guards it.
    let deleted = match selection {
        Some(selection) => pool
            .transaction(None, async |tx| delete_selection(tx, &selection).await)
            .await
            .map_err(transaction_failure)?
            .ok_or_else(|| internal("project index is busy"))?,
        None => 0,
    };
    if deleted == 0 {
        return Ok(json!({"status": "ok", "project_id": project_id, "note": "not indexed"}));
    }
    Ok(json!({
        "status": "ok", "project_id": project_id,
        "stores": {
            "graph": {"status": "skipped"},
            "vector": {"status": "skipped"},
            "hub": {"status": "ok", "deleted": {
                "symbols": 0, "files": 0, "imports": 0, "calls": 0,
                "content_chunks": 0, "projects": deleted,
            }},
        },
        "failed_stores": [],
    }))
}

/// Delete the selector while holding the CLI's project lock, or `None` while
/// another holder keeps it past [`LOCK_WAIT`].
async fn delete_selection(
    tx: &Transaction<'_>,
    selection: &Selection,
) -> Result<Option<u64>, TransactionError> {
    let started = Instant::now();
    while !tx
        .query_one(
            "SELECT pg_try_advisory_xact_lock($1)",
            &[&selection.lock_key],
        )
        .await?
        .try_get::<_, bool>(0)?
    {
        if started.elapsed() >= LOCK_WAIT {
            return Ok(None);
        }
        tokio::time::sleep(LOCK_POLL).await;
    }
    let mut deleted = 0;
    for statement in MACHINE_SELECTOR_DELETES {
        deleted = tx
            .execute(statement, &[&selection.machine_id, &selection.project_id])
            .await?;
    }
    Ok(Some(deleted))
}

/// A lost write fence, like any other failure, is a 500; only an unreachable
/// hub is a 503.
fn transaction_failure(error: TransactionError) -> Box<Response> {
    match &error {
        TransactionError::Pool(_) => hub_unavailable(),
        TransactionError::Server(cause) | TransactionError::IndeterminateCommit(cause)
            if cause.is_closed() =>
        {
            hub_unavailable()
        }
        _ => internal("invalidate hub code index"),
    }
}

pub(super) async fn request_body(request: Request) -> Result<Value, Box<Response>> {
    let body_is_json = request
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| json_media_type(value.as_bytes()));
    let bytes = Bytes::from_request(request, &())
        .await
        .map_err(IntoResponse::into_response)?;
    if bytes.is_empty() {
        Ok(Value::Null)
    } else if body_is_json {
        let text = json_text(&bytes).ok_or_else(|| {
            detail(
                StatusCode::BAD_REQUEST,
                "There was an error parsing the body",
            )
        })?;
        serde_json::from_str(&text).map_err(|error| invalid_json(text.as_bytes(), &error))
    } else {
        Ok(Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    }
}

fn invalidation_project(body: Value) -> Result<String, Box<Response>> {
    let Some(fields) = body.as_object() else {
        let error = if body.is_null() {
            json!({"type": "missing", "loc": ["body"], "msg": "Field required", "input": null})
        } else {
            json!({"type": "model_attributes_type", "loc": ["body"],
                   "msg": "Input should be a valid dictionary or object to extract fields from", "input": body})
        };
        return Err(validation_error(error));
    };
    let Some(project) = fields.get("project_id") else {
        return Err(validation_error(json!({
            "type": "missing", "loc": ["body", "project_id"], "msg": "Field required", "input": body,
        })));
    };
    let project = project.as_str().ok_or_else(|| {
        validation_error(json!({"type": "string_type", "loc": ["body", "project_id"],
                               "msg": "Input should be a valid string", "input": project}))
    })?;
    Ok(project.to_owned())
}

fn invalid_json(bytes: &[u8], error: &serde_json::Error) -> Box<Response> {
    let line_start = bytes
        .split_inclusive(|byte| *byte == b'\n')
        .take(error.line().saturating_sub(1))
        .map(<[u8]>::len)
        .sum::<usize>();
    let column = error.column().saturating_sub(usize::from(!error.is_eof()));
    let offset = (line_start + column).min(bytes.len());
    let diagnostic = error.to_string();
    let reason = diagnostic
        .split_once(" at line ")
        .map_or(diagnostic.as_str(), |(reason, _)| reason);
    let previous = bytes[..offset]
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace());
    let previous_byte = previous.map(|index| bytes[index]);
    let message = match reason {
        "key must be a string" | "expected `\"`" => {
            "Expecting property name enclosed in double quotes"
        }
        "EOF while parsing an object" if matches!(previous_byte, Some(b'{' | b',')) => {
            "Expecting property name enclosed in double quotes"
        }
        "trailing comma" if bytes.get(offset) == Some(&b'}') => {
            "Illegal trailing comma before end of object"
        }
        "trailing comma" => "Illegal trailing comma before end of array",
        "expected `:`" => "Expecting ':' delimiter",
        "expected `,` or `}`" | "expected `,` or `]`" => "Expecting ',' delimiter",
        "trailing characters" => "Extra data",
        "invalid escape" => "Invalid \\escape",
        _ => "Expecting value",
    };
    let offset = if reason == "trailing comma" && previous_byte == Some(b',') {
        previous.unwrap_or(offset)
    } else {
        offset
    };
    let position = String::from_utf8_lossy(&bytes[..offset]).chars().count();
    validation_error(json!({"type": "json_invalid", "loc": ["body", position],
                            "msg": "JSON decode error", "input": {}, "ctx": {"error": message}}))
}

fn validation_error(error: Value) -> Box<Response> {
    validation_errors(vec![error])
}

pub(super) fn validation_errors(errors: Vec<Value>) -> Box<Response> {
    Box::new(
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": errors})),
        )
            .into_response(),
    )
}

fn indexer_unavailable() -> Box<Response> {
    Box::new(
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "Code indexer not available"})),
        )
            .into_response(),
    )
}

fn hub_unavailable() -> Box<Response> {
    let (status, body) = http::python::hub_unavailable();
    Box::new((status, Json(body)).into_response())
}

fn internal(operation: &str) -> Box<Response> {
    log::error!("code_index: {operation} failed");
    let error = DomainError::new(DomainErrorClass::Internal, operation);
    let (status, body) = http::python::internal_500(&error);
    Box::new((status, Json(body)).into_response())
}
