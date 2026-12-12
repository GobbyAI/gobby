//! The session artifact routes, ported from Python's `get_session_token_events`
//! (routes/sessions/core.py) and `update_session_summary` (routes/sessions/analytics.py).

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::http::{Method, Response, StatusCode};
use axum::routing::{get, post};
use chrono::Utc;
use gobby_core::admission::{self, Admission, Caller, Refusal, query_pairs};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::mutations::{PREFIX, unavailable};
use super::{admit, detail, internal_error, json_response, session_reply, truthy};
use crate::events::StatusEffects;
use crate::family::SessionsHost;
use crate::model::SessionRow;
use crate::mutate::{StatusSink, dispatch_after_commit};
use crate::refs::python_uuid;
use crate::store::session_row;
use crate::token_events::{TokenEventClock, list_session_events};

const TOKEN_EVENTS: &str = "/token-events";
const UPDATE_SUMMARY: &str = "/api/sessions/update_summary";
const DEFAULT_LIMIT: i64 = 500;
const MAX_LIMIT: i64 = 2000;

pub(super) fn claims(parts: &Parts) -> bool {
    let path = parts.uri.path();
    if parts.method == Method::POST {
        return path == UPDATE_SUMMARY;
    }

    // Confined browser reads stay on Python until the scoped-404 pair removes the exclusion.
    parts.method == Method::GET
        && path
            .strip_prefix(PREFIX)
            .and_then(|rest| rest.strip_suffix(TOKEN_EVENTS))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        && !matches!(
            admission::of(parts),
            Admission::Admitted(Caller::BrowserConfined(_))
        )
}

pub(super) fn router<S: SessionsHost>() -> Router<S> {
    Router::new()
        .route(
            "/api/sessions/{session_id}/token-events",
            get(token_events::<S>),
        )
        .route(UPDATE_SUMMARY, post(update_summary::<S>))
}

fn not_found() -> Response<Body> {
    detail(StatusCode::NOT_FOUND, "Session not found")
}

async fn token_events<S: SessionsHost>(State(host): State<S>, request: Request) -> Response<Body> {
    let (parts, _) = request.into_parts();
    let confined = match admit(admission::of(&parts)) {
        Ok(confined) => confined,
        Err(refusal) => return refusal.into_response(),
    };
    let query = query_pairs(parts.uri.query().unwrap_or_default());
    // Starlette keeps the last of a repeated parameter.
    let last = |name: &str| {
        query
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let limit = match limit(last("limit")) {
        Ok(limit) => limit,
        Err(detail) => {
            return json_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                &json!({ "detail": detail }),
            );
        }
    };
    let Some(services) = host.session_services() else {
        return unavailable();
    };
    let Some(reference) = parts
        .uri
        .path()
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.strip_suffix(TOKEN_EVENTS))
    else {
        return not_found();
    };
    let Some(session_id) = python_uuid(reference) else {
        return not_found();
    };
    let row = services
        .pool()
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            session_row(tx, session_id).await
        })
        .await;
    let project_id = match row {
        Ok(Some(row)) => row.project_id,
        Ok(None) => return not_found(),
        Err(_) => return internal_error(),
    };
    // A confined caller reads only its own project's sessions; another project's
    // session reads as missing, before any event is read.
    if confined.is_some_and(|project| Uuid::parse_str(&project) != Ok(project_id)) {
        return not_found();
    }
    let now = parts
        .extensions
        .get::<TokenEventClock>()
        .map_or_else(Utc::now, |clock| clock.0);
    match list_session_events(services.pool(), session_id, limit, last("since"), now).await {
        Ok(events) => json_response(
            StatusCode::OK,
            &json!({ "session_id": reference, "count": events.len(), "events": events }),
        ),
        Err(_) => internal_error(),
    }
}

/// FastAPI's `Query(500, ge=1, le=2000)`, or the validation errors it answers 422 with.
fn limit(raw: Option<&str>) -> Result<i64, Value> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_LIMIT);
    };
    let error = |kind: &str, message: &str, context: Option<Value>| {
        let mut error =
            json!({ "type": kind, "loc": ["query", "limit"], "msg": message, "input": raw });
        if let Some(context) = context {
            error["ctx"] = context;
        }
        json!([error])
    };
    let text = raw.trim();
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let value = match text.parse::<i64>() {
        Ok(value) => value,
        // Python integers do not overflow; an out-of-range one fails only the bounds.
        Err(_) if !unsigned.is_empty() && unsigned.bytes().all(|byte| byte.is_ascii_digit()) => {
            if text.starts_with('-') {
                i64::MIN
            } else {
                i64::MAX
            }
        }
        Err(_) => {
            return Err(error(
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
                None,
            ));
        }
    };
    if value < 1 {
        Err(error(
            "greater_than_equal",
            "Input should be greater than or equal to 1",
            Some(json!({ "ge": 1 })),
        ))
    } else if value > MAX_LIMIT {
        Err(error(
            "less_than_equal",
            "Input should be less than or equal to 2000",
            Some(json!({ "le": MAX_LIMIT })),
        ))
    } else {
        Ok(value)
    }
}

async fn update_summary<S: SessionsHost>(
    State(host): State<S>,
    request: Request,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let admission = admission::of(&parts);
    // The door refuses a confined browser before dispatch; the route refuses it too.
    if matches!(admission, Admission::Admitted(Caller::BrowserConfined(_))) {
        return Refusal::new(StatusCode::FORBIDDEN, Some("browser_authority_refused"))
            .into_response();
    }
    if let Err(refusal) = admit(admission) {
        return refusal.into_response();
    }
    let Some(services) = host.session_services() else {
        return unavailable();
    };
    let Some(body) = json_object(body).await else {
        return internal_error();
    };
    if !truthy(body.get("session_id")) || !truthy(body.get("summary_path")) {
        return detail(
            StatusCode::BAD_REQUEST,
            "Required fields: session_id, summary_path",
        );
    }
    let (Some(id), Some(path)) = (
        body.get("session_id")
            .and_then(Value::as_str)
            .and_then(python_uuid),
        body.get("summary_path").and_then(Value::as_str),
    ) else {
        return internal_error();
    };
    let sink = services.sink();
    let updated = services
        .pool()
        .transaction(None, async |tx| {
            write_summary_path(tx, id, path, sink).await
        })
        .await;
    match updated {
        Ok(Some(row)) => session_reply(Some(row)),
        Ok(None) => not_found(),
        Err(_) => internal_error(),
    }
}

/// The JSON object body Python's `request.json()` and `body.get` accept.
async fn json_object(body: Body) -> Option<Map<String, Value>> {
    let bytes = to_bytes(body, usize::MAX).await.ok()?;
    match serde_json::from_str(&admission::json_text(&bytes)?) {
        Ok(Value::Object(body)) => Some(body),
        _ => None,
    }
}

/// Python's `update_summary` with only a path: the path is stored verbatim, never
/// dereferenced, with a fresh `updated_at`; the committed row is announced once.
async fn write_summary_path(
    tx: &Transaction<'_>,
    id: Uuid,
    path: &str,
    sink: StatusSink,
) -> Result<Option<SessionRow>, TransactionError> {
    tx.execute(
        "UPDATE sessions SET summary_path = $2, updated_at = $3 WHERE id = $1",
        &[&id, &path, &Utc::now()],
    )
    .await?;
    let row = session_row(tx, id).await?;
    if let Some(row) = &row {
        let effects = StatusEffects {
            session_id: id,
            project_id: row.project_id,
            event: "session_updated",
            transition: None,
        };
        dispatch_after_commit(tx, sink, effects);
    }
    Ok(row)
}
