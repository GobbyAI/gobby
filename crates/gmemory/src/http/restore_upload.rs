use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, FromRequest, Request, State},
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use gobby_core::admission::{Admission, Caller};
use serde_json::{Value, json};

use super::{ReadyState, Reply, StoreState, admit_ready, error, internal_error, not_ready};
use crate::PreparedMemoryRestore;

const PATH: &str = "/api/memories/backup/restore";
const LIMIT_KEY: &str = "memory_backup.restore_max_bytes";
const DEFAULT_LIMIT: u64 = 128 * 1024 * 1024;

pub(crate) fn claims(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == PATH
}

pub(crate) fn router<S: Clone + Send + Sync + 'static>(ready: ReadyState) -> Router<S> {
    Router::new()
        .route(PATH, post(restore))
        .route_layer(middleware::from_fn_with_state(ready.clone(), admit_ready))
        .route_layer(middleware::from_fn(admit_upload))
        .with_state(ready.0)
}

async fn admit_upload(request: Request, next: Next) -> Response {
    match request.extensions().get::<Admission>() {
        Some(Admission::Admitted(Caller::ApiKey { .. } | Caller::BreakGlass)) => {
            next.run(request).await
        }
        Some(Admission::Admitted(_)) => error(
            StatusCode::FORBIDDEN,
            "Memory restore upload requires operator API credentials",
        )
        .into_response(),
        Some(Admission::Rejected(refusal)) => refusal.clone().into_response(),
        _ => error(StatusCode::UNAUTHORIZED, "Authentication required").into_response(),
    }
}

async fn restore(State(state): State<StoreState>, mut request: Request) -> Reply {
    let store = state.get().ok_or_else(not_ready)?;
    let epoch = store.family_context().config_epoch();
    let limit = epoch
        .active_values
        .get(LIMIT_KEY)
        .map_or(Some(DEFAULT_LIMIT), Value::as_u64)
        .and_then(|limit| usize::try_from(limit).ok())
        .filter(|limit| *limit > 0)
        .ok_or_else(not_ready)?;
    DefaultBodyLimit::max(limit).apply(&mut request);
    let bytes = Bytes::from_request(request, &()).await.map_err(|failure| {
        if failure.status() == StatusCode::PAYLOAD_TOO_LARGE {
            error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Memory backup exceeds memory_backup.restore_max_bytes",
            )
        } else {
            error(StatusCode::BAD_REQUEST, "Could not read the memory backup")
        }
    })?;
    let prepared = tokio::task::spawn_blocking(move || {
        let text = std::str::from_utf8(&bytes).map_err(|_| {
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Memory backup is not valid UTF-8",
            )
        })?;
        PreparedMemoryRestore::parse(text)
            .map_err(|failure| error(StatusCode::UNPROCESSABLE_ENTITY, &failure.to_string()))
    })
    .await
    .map_err(|_| internal_error())??;
    let restored = prepared
        .apply(store.shared_pool())
        .await
        .map_err(|failure| {
            if failure.rejected() {
                error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Memory backup has invalid records or references a project that does not exist",
                )
            } else {
                internal_error()
            }
        })?;
    Ok(Json(json!({"restored": restored})))
}
