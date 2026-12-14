use std::sync::Arc;

use axum::response::Response;
use gobby_core::casefold::casefold;
use gobby_core::domain_error::{DomainError, http::python::internal_500};

use super::json_response;
use super::usage::{CapacitySnapshot, UsageError, UsageService};

pub(super) const PATH: &str = "/api/providers/{provider}/usage";

pub(super) fn matches(path: &str) -> bool {
    path.strip_prefix("/api/providers/")
        .and_then(|path| path.strip_suffix("/usage"))
        .is_some_and(|provider| !provider.is_empty() && !provider.contains('/'))
}

pub(super) async fn response(service: Option<&Arc<UsageService>>, provider: &str) -> Response {
    let provider = casefold(gobby_core::admission::py_strip(provider));
    if provider.is_empty() {
        return usage_error(UsageError::EmptyProvider);
    }
    let snapshot = match service {
        Some(service) => match service.get(&provider).await {
            Ok(snapshot) => snapshot,
            Err(error) => return usage_error(error),
        },
        None => CapacitySnapshot::unknown(&provider, "provider capacity service unavailable"),
    };
    json_response(&snapshot.to_json())
}

fn usage_error(error: UsageError) -> Response {
    tracing::error!("Provider usage request failed");
    let (status, body) = internal_500(&DomainError::internal(error));
    let mut response = json_response(&body);
    *response.status_mut() = status;
    response
}
