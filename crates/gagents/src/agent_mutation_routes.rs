//! Dormant HTTP adapter for cancelling an agent run with TERM.

use axum::{
    body::Body,
    http::{Method, Response, StatusCode, header},
};
use gobby_core::{
    admission::Caller,
    family::FamilyContext,
    postgres_pool::Transaction,
    route_family::{BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim},
    session_ref::python_uuid,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::runs::{AgentRunRow, RunReadError, RunRowRead, store::HubRuns};

pub(crate) const CLAIM: RouteClaim = RouteClaim {
    method: Some(Method::POST),
    path: PathMatch::Template("/api/agents/runs/{}/cancel"),
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
};

/// Effects of an admitted HTTP TERM request. The service owns cancellation and delivery.
pub struct CancelHandler(
    pub  for<'a> fn(
        &'a FamilyContext,
        &'a Caller,
        AgentRunRow,
    ) -> BoxFut<'a, Result<Cancelled, CancelError>>,
);

/// The process result and its classification by the termination service.
pub struct Cancelled {
    pub confirmed: bool,
    pub result: Value,
}

/// Failures that the route renders outside the normal cancellation envelope.
pub enum CancelError {
    ShuttingDown,
    Failed,
}

pub(crate) fn run_ref(path: &str) -> Option<&str> {
    let id = path
        .strip_prefix("/api/agents/runs/")?
        .strip_suffix("/cancel")?;
    (!id.is_empty() && !id.contains('/')).then_some(id)
}

pub(crate) async fn serve(ctx: &FamilyContext, caller: &Caller, run_id: &str) -> Response<Body> {
    let Some(id) = python_uuid(run_id).and_then(|id| Uuid::parse_str(&id).ok()) else {
        return missing(run_id);
    };
    let Some(pool) = ctx.serve_pool() else {
        return detail(StatusCode::SERVICE_UNAVAILABLE, "hub unavailable");
    };
    let user = match caller {
        Caller::ApiKey { user_id, .. } | Caller::Browser { user_id } => Some(user_id.as_str()),
        Caller::BrowserConfined(scope) => Some(scope.user_id.as_str()),
        _ => None,
    };
    match pool
        .read_snapshot(async |tx| lookup(tx, id, user).await)
        .await
    {
        Ok(Lookup::Missing) => missing(run_id),
        Ok(Lookup::MachineRefused(code)) => detail(StatusCode::FORBIDDEN, code),
        Ok(Lookup::Inactive(status)) => detail(
            StatusCode::BAD_REQUEST,
            format!("Agent run '{run_id}' is not active (status={status})"),
        ),
        Ok(Lookup::Active(run)) => {
            let Some(handler) = ctx.extension::<CancelHandler>() else {
                return detail(StatusCode::SERVICE_UNAVAILABLE, "hub unavailable");
            };
            match (handler.0)(ctx, caller, *run).await {
                Ok(answer) => response(
                    StatusCode::OK,
                    json!({
                        "status": if answer.confirmed { "success" } else { "error" },
                        "result": answer.result,
                    }),
                ),
                Err(CancelError::ShuttingDown) => detail(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Daemon shutdown is in progress",
                ),
                Err(CancelError::Failed) => internal_error(),
            }
        }
        Err(_) => internal_error(),
    }
}

enum Lookup {
    Missing,
    MachineRefused(&'static str),
    Inactive(String),
    Active(Box<AgentRunRow>),
}

async fn lookup(
    tx: &Transaction<'_>,
    id: Uuid,
    user: Option<&str>,
) -> Result<Lookup, RunReadError> {
    // Older rows can carry terminal status text outside the typed run-state enum.
    let row = tx
        .query_opt(
            "SELECT r.status, m.id, m.owner_user_id FROM agent_runs r
         LEFT JOIN machines m ON m.id = r.machine_id WHERE r.id = $1",
            &[&id],
        )
        .await?;
    let Some(row) = row else {
        return Ok(Lookup::Missing);
    };
    if let Some(user) = user {
        if row.get::<_, Option<Uuid>>(1).is_none() {
            return Ok(Lookup::MachineRefused("machine_not_found"));
        }
        let owner = row.get::<_, Option<Uuid>>(2);
        if !owner.is_some_and(|owner| Uuid::parse_str(user).is_ok_and(|user| user == owner)) {
            return Ok(Lookup::MachineRefused("machine_not_owned"));
        }
    }
    let status: String = row.get(0);
    Ok(match status.as_str() {
        "pending" | "running" => HubRuns
            .run_row(tx, id)
            .await?
            .map_or(Lookup::Missing, |run| Lookup::Active(Box::new(run))),
        _ => Lookup::Inactive(status),
    })
}

fn missing(run_id: &str) -> Response<Body> {
    detail(
        StatusCode::NOT_FOUND,
        format!("Agent run '{run_id}' not found"),
    )
}

fn internal_error() -> Response<Body> {
    detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

fn detail(status: StatusCode, detail: impl Into<Value>) -> Response<Body> {
    response(status, json!({"detail": detail.into()}))
}

fn response(status: StatusCode, body: Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    response
}

pub(crate) const CLEANUP_PATH: &str = "/api/agents/cleanup";

pub(crate) const CLEANUP_CLAIM: RouteClaim = RouteClaim {
    method: Some(Method::POST),
    path: PathMatch::Exact(CLEANUP_PATH),
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
};

/// Runs the lifecycle owner's acknowledged cleanup sweep with the request's timeout.
pub struct CleanupHandler(
    pub for<'a> fn(&'a FamilyContext, u64) -> BoxFut<'a, anyhow::Result<Vec<Uuid>>>,
);

pub(crate) async fn cleanup(
    ctx: &FamilyContext,
    request: axum::http::Request<Body>,
) -> Response<Body> {
    use axum::{body::Bytes, extract::FromRequest, response::IntoResponse};

    let bytes = match Bytes::from_request(request, &()).await {
        Ok(bytes) => bytes,
        Err(rejection) => {
            if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                return rejection.into_response();
            }
            return detail(
                StatusCode::BAD_REQUEST,
                "There was an error parsing the body",
            );
        }
    };
    let timeout = match cleanup_timeout(&bytes) {
        Ok(timeout) => timeout,
        Err(error) => return detail(StatusCode::UNPROCESSABLE_ENTITY, json!([error])),
    };
    let Some(handler) = ctx.extension::<CleanupHandler>() else {
        return detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Agent lifecycle monitor is unavailable",
        );
    };
    match (handler.0)(ctx, timeout).await {
        Ok(run_ids) => response(StatusCode::OK, json!({"run_ids": run_ids})),
        Err(_) => internal_error(),
    }
}

fn cleanup_timeout(bytes: &[u8]) -> Result<u64, Value> {
    let input = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(bytes).map_err(|error| {
            json!({
                "type": "json_invalid", "loc": ["body", error.column().saturating_sub(1)],
                "msg": "JSON decode error", "input": {}, "ctx": {"error": "Invalid JSON"},
            })
        })?
    };
    let values = match &input {
        Value::Object(values) => values,
        Value::Null => {
            return Err(json!({
                "type": "missing", "loc": ["body"], "msg": "Field required", "input": null,
            }));
        }
        _ => {
            return Err(json!({
                "type": "model_attributes_type", "loc": ["body"],
                "msg": "Input should be a valid dictionary or object to extract fields from",
                "input": input,
            }));
        }
    };
    let Some(value) = values.get("timeout_minutes") else {
        return Ok(30);
    };
    let as_error = |kind, message| {
        json!({
            "type": kind, "loc": ["body", "timeout_minutes"], "msg": message, "input": value,
        })
    };
    let integer = match value {
        Value::Bool(boolean) => i128::from(*boolean),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                i128::from(integer)
            } else if let Some(integer) = number.as_u64() {
                i128::from(integer)
            } else if let Some(float) = number.as_f64() {
                if float.fract() != 0.0 {
                    return Err(as_error(
                        "int_from_float",
                        "Input should be a valid integer, got a number with a fractional part",
                    ));
                }
                float as i128
            } else {
                return Err(as_error("int_type", "Input should be a valid integer"));
            }
        }
        Value::String(string) => string.trim().parse::<i128>().map_err(|_| {
            as_error(
                "int_parsing",
                "Input should be a valid integer, unable to parse string as an integer",
            )
        })?,
        _ => return Err(as_error("int_type", "Input should be a valid integer")),
    };
    if integer < 1 {
        return Err(json!({
            "type": "greater_than_equal", "loc": ["body", "timeout_minutes"],
            "msg": "Input should be greater than or equal to 1", "input": value,
            "ctx": {"ge": 1},
        }));
    }
    Ok(u64::try_from(integer).unwrap_or(u64::MAX))
}
