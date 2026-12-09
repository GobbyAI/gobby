//! The operator's dirty path approval route, ported from Python's
//! `routes/sessions/dirty_paths.py`. Only a verified API key may approve.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::http::{Method, Response, StatusCode};
use axum::routing::post;
use gobby_core::admission::{self, Admission, Caller, Refusal};
use gobby_core::domain_error::DomainErrorClass;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::TransactionError;
use serde_json::{Map, Value, json};

use super::mutations::{
    PREFIX, body_fields, body_value, error, text_error, unavailable, unprocessable,
};
use super::{admit, detail, internal_error, json_response};
use crate::family::SessionsHost;
use crate::operator::{Approval, approve_dirty_paths};
use crate::refs::{python_uuid, resolve_session_ref};

/// Python's longest reason, in characters.
const REASON_LIMIT: usize = 500;

pub(super) fn router<S: SessionsHost>() -> Router<S> {
    Router::new().route(
        "/api/sessions/{session_id}/dirty-path-approvals",
        post(approve::<S>),
    )
}

pub(super) fn claims(parts: &Parts) -> bool {
    let action = parts
        .uri
        .path()
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.split_once('/'));
    parts.method == Method::POST
        && matches!(action, Some((_, "dirty-path-approvals")))
        // Python admits a confined browser to reads only, through its own route list.
        && !matches!(
            admission::of(parts),
            Admission::Admitted(Caller::BrowserConfined(_))
        )
}

async fn approve<S: SessionsHost>(
    State(host): State<S>,
    Path(reference): Path<String>,
    request: Request,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    answer(&host, &reference, &parts, body)
        .await
        .unwrap_or_else(|refused| *refused)
}

async fn answer<S: SessionsHost>(
    host: &S,
    reference: &str,
    parts: &Parts,
    body: Body,
) -> Result<Response<Body>, Box<Response<Body>>> {
    let admission = admission::of(parts);
    admit(admission).map_err(Refusal::into_response)?;
    let bytes = to_bytes(body, usize::MAX)
        .await
        .map_err(|_| internal_error())?;
    let (checkout_root, paths, reason) = body_value(&parts.headers, &bytes)
        .and_then(|body| body_fields(body).and_then(fields).map_err(unprocessable))
        .map_err(|(status, body)| json_response(status, &body))?;
    let Admission::Admitted(Caller::ApiKey {
        user_id, key_id, ..
    }) = admission
    else {
        return Err(Box::new(detail(
            StatusCode::FORBIDDEN,
            "Operator API key required",
        )));
    };
    let services = host.session_services().ok_or_else(unavailable)?;
    let pool = services.pool();
    let session_id = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            let found = resolve_session_ref(tx, reference, None).await?;
            Ok(found.or_python_error(reference, None))
        })
        .await
        .map_err(|_| internal_error())?
        .map_err(|error| detail(StatusCode::NOT_FOUND, &error))?;
    let machine_id = read_machine_id_from_home(services.home())
        .ok()
        .and_then(|machine| python_uuid(&machine))
        .ok_or_else(internal_error)?;
    let approval = Approval {
        checkout_root,
        paths,
        reason,
        approved_by: format!("{user_id}/{key_id}"),
    };
    match approve_dirty_paths(pool, machine_id, session_id, approval).await {
        Ok(answer) => Ok(json_response(StatusCode::OK, &answer)),
        Err(refused) if refused.class() == DomainErrorClass::Validation => {
            Err(Box::new(detail(StatusCode::BAD_REQUEST, refused.message())))
        }
        Err(_) => Err(Box::new(internal_error())),
    }
}

/// The checkout root, paths and reason, or FastAPI's list of errors.
fn fields(body: Map<String, Value>) -> Result<(String, Vec<String>, String), Vec<Value>> {
    let mut errors: Vec<Value> = text_error(&body, "checkout_root", true)
        .into_iter()
        .collect();
    let mut paths = Vec::new();
    match body.get("paths") {
        None => errors.push(error(
            "missing",
            json!(["body", "paths"]),
            "Field required",
            &Value::Object(body.clone()),
        )),
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                match item {
                    Value::String(path) => paths.push(path.clone()),
                    other => errors.push(error(
                        "string_type",
                        json!(["body", "paths", index]),
                        "Input should be a valid string",
                        other,
                    )),
                }
            }
        }
        Some(other) => errors.push(error(
            "list_type",
            json!(["body", "paths"]),
            "Input should be a valid list",
            other,
        )),
    }
    errors.extend(text_error(&body, "reason", true));
    let text = |field: &str| {
        body.get(field)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let reason = text("reason");
    if let Some(given @ Value::String(_)) = body.get("reason") {
        let refused = if reason.is_empty() {
            Some((
                "string_too_short",
                "String should have at least 1 character".to_owned(),
                json!({"min_length": 1}),
            ))
        } else if reason.chars().count() > REASON_LIMIT {
            Some((
                "string_too_long",
                format!("String should have at most {REASON_LIMIT} characters"),
                json!({"max_length": REASON_LIMIT}),
            ))
        } else {
            None
        };
        if let Some((kind, message, context)) = refused {
            let mut refused = error(kind, json!(["body", "reason"]), &message, given);
            refused["ctx"] = context;
            errors.push(refused);
        }
    }
    if errors.is_empty() {
        Ok((text("checkout_root"), paths, reason))
    } else {
        Err(errors)
    }
}
