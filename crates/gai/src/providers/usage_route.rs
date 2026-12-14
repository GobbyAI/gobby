use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use gobby_core::casefold::casefold;

use super::json_response;
use super::usage::{CapacitySnapshot, UsageService};

pub(super) const PATH: &str = "/api/providers/{provider}/usage";

pub(super) fn matches(path: &str) -> bool {
    path.strip_prefix("/api/providers/")
        .and_then(|path| path.strip_suffix("/usage"))
        .is_some_and(|provider| !provider.is_empty() && !provider.contains('/'))
}

pub(super) async fn response(service: Option<&Arc<UsageService>>, provider: &str) -> Response {
    let provider = casefold(provider.trim());
    if provider.is_empty() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let snapshot = match service {
        Some(service) => match service.get(&provider).await {
            Ok(snapshot) => snapshot,
            Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
        None => CapacitySnapshot::unknown(&provider, "provider capacity service unavailable"),
    };
    json_response(&snapshot.to_json())
}
