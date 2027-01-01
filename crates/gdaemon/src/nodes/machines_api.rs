//! Caller-scoped machine inventory, including this process's live channels.
use super::{NativeRoutes, registry::Registry};
use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Request, StatusCode},
    response::Response,
    routing::get,
};
use deadpool_postgres::tokio_postgres::Row;
use gobby_core::domain_error::{DomainError, DomainErrorClass, http};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use std::time::SystemTime;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tower_service::Service;
use uuid::Uuid;

const COLUMNS: &str = "id, ref, hostname, os, label, tailscale_name, first_seen, \
    last_seen, last_heartbeat_at, node_version";

pub fn is_route(path: &str) -> bool {
    path == "/api/machines" || path.starts_with("/api/machines/")
}

pub fn router(native: NativeRoutes) -> Router {
    Router::new()
        .route("/api/machines", get(list))
        .route("/api/machines/{id}", get(item))
        .fallback(route_not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(native)
}

pub async fn handle(mut router: Router, request: Request<Body>) -> Response {
    match router.call(request).await {
        Ok(response) => response,
        Err(error) => match error {},
    }
}

async fn route_not_found(headers: HeaderMap) -> Response {
    if caller(&headers).is_none() {
        missing_auth()
    } else {
        not_found()
    }
}

async fn method_not_allowed(headers: HeaderMap) -> Response {
    if caller(&headers).is_none() {
        missing_auth()
    } else {
        error(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "Method not allowed",
        )
    }
}

fn sources(native: &NativeRoutes) -> (Option<&Pool>, Option<&Registry>) {
    match native {
        NativeRoutes::Standalone(pool) => (pool.as_deref(), None),
        NativeRoutes::Hub(nodes) => (Some(&nodes.db), Some(&nodes.registry)),
    }
}

fn caller(headers: &HeaderMap) -> Option<Uuid> {
    headers
        .get("x-gobby-user-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

async fn list(State(native): State<NativeRoutes>, headers: HeaderMap) -> Response {
    let Some(user) = caller(&headers) else {
        return missing_auth();
    };
    let (Some(pool), registry) = sources(&native) else {
        return unavailable();
    };
    let result = async {
        let client = pool.get().await?;
        let rows = client
            .query(
                &format!(
                    "SELECT {COLUMNS} FROM machines WHERE owner_user_id=$1 ORDER BY first_seen, id"
                ),
                &[&user],
            )
            .await?;
        let target_release = target_release(registry);
        rows.iter()
            .map(|row| machine(row, registry, target_release.as_deref()))
            .collect::<anyhow::Result<Vec<_>>>()
    }
    .await;
    match result {
        Ok(machines) => crate::front_door::health::json_response(
            StatusCode::OK,
            json!({"machines": machines}),
            false,
        ),
        Err(_) => unavailable(),
    }
}

async fn item(
    State(native): State<NativeRoutes>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let Some(user) = caller(&headers) else {
        return missing_auth();
    };
    let (Some(pool), registry) = sources(&native) else {
        return unavailable();
    };
    let Ok(id) = id.parse::<Uuid>() else {
        return not_found();
    };
    let result = async {
        let client = pool.get().await?;
        let row = client
            .query_opt(
                &format!("SELECT {COLUMNS} FROM machines WHERE owner_user_id=$1 AND id=$2"),
                &[&user, &id],
            )
            .await?;
        let target_release = target_release(registry);
        row.as_ref()
            .map(|row| machine(row, registry, target_release.as_deref()))
            .transpose()
    }
    .await;
    match result {
        Ok(Some(machine)) => {
            crate::front_door::health::json_response(StatusCode::OK, machine, false)
        }
        Ok(None) => not_found(),
        Err(_) => unavailable(),
    }
}

fn target_release(registry: Option<&Registry>) -> Option<String> {
    registry
        .and_then(|registry| registry.release_target_cache().current())
        .map(|version| version.to_string())
}

fn machine(
    row: &Row,
    registry: Option<&Registry>,
    target_release: Option<&str>,
) -> anyhow::Result<Value> {
    let id: Uuid = row.try_get("id")?;
    let readiness = registry
        .map(|registry| registry.readiness(id))
        .unwrap_or_default();
    let refusal = readiness.refusal.map(|record| {
        json!({
            "reason": record.refusal.reason,
            "message": record.refusal.message,
            "at": record.at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
        })
    });
    Ok(json!({
        "id": id.to_string(),
        "ref": row.try_get::<_, Option<i32>>("ref")?,
        "hostname": row.try_get::<_, Option<String>>("hostname")?,
        "os": row.try_get::<_, Option<String>>("os")?,
        "label": row.try_get::<_, Option<String>>("label")?,
        "tailscale_name": row.try_get::<_, Option<String>>("tailscale_name")?,
        "first_seen": timestamp(row, "first_seen")?,
        "last_seen": timestamp(row, "last_seen")?,
        "last_heartbeat_at": timestamp(row, "last_heartbeat_at")?,
        "node_version": row.try_get::<_, Option<String>>("node_version")?,
        "connected": readiness.connected,
        "target_release": target_release,
        "refusal": refusal,
    }))
}

fn timestamp(row: &Row, column: &str) -> anyhow::Result<Option<String>> {
    row.try_get::<_, Option<SystemTime>>(column)?
        .map(|value| OffsetDateTime::from(value).format(&Rfc3339))
        .transpose()
        .map_err(Into::into)
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    crate::front_door::health::json_response(
        status,
        json!({"error": message, "code": code}),
        status == StatusCode::SERVICE_UNAVAILABLE,
    )
}

/// A coded envelope whose status comes from the error's class; a 503 carries the retry
/// hint, as [`error`] does.
fn domain_error(class: DomainErrorClass, code: &str, message: &str) -> Response {
    let (status, body) = http::coded(&DomainError::new(class, message), code);
    crate::front_door::health::json_response(
        status,
        body,
        status == StatusCode::SERVICE_UNAVAILABLE,
    )
}

fn unavailable() -> Response {
    domain_error(
        DomainErrorClass::Unavailable,
        "machines_unavailable",
        "Machine inventory is unavailable",
    )
}

fn missing_auth() -> Response {
    error(
        StatusCode::UNAUTHORIZED,
        "missing_auth",
        "A valid API key is required",
    )
}

fn not_found() -> Response {
    domain_error(
        DomainErrorClass::Missing,
        "machine_not_found",
        "Machine not found",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::CONTENT_TYPE;
    use http_body_util::BodyExt;

    async fn parts(response: Response) -> (StatusCode, Option<String>, Value) {
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        let body = serde_json::from_slice(&bytes).expect("body is JSON");
        (status, content_type, body)
    }

    #[tokio::test]
    async fn unavailable_and_not_found_bodies_are_pinned() {
        assert_eq!(
            parts(unavailable()).await,
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("application/json".to_owned()),
                json!({"error": "Machine inventory is unavailable", "code": "machines_unavailable"}),
            )
        );
        assert_eq!(
            parts(not_found()).await,
            (
                StatusCode::NOT_FOUND,
                Some("application/json".to_owned()),
                json!({"error": "Machine not found", "code": "machine_not_found"}),
            )
        );
    }
}
