//! Native memory route family.

use axum::http::request::Parts;
use axum::{Json, Router, http::StatusCode, routing::get};
use gobby_core::route_family::RouteFamily;
use serde_json::{Value, json};

#[derive(Default)]
pub struct MemoryFamily;

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for MemoryFamily {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/memories"]
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }

    fn router(&self) -> Router<S> {
        Router::new()
            .route("/api/memories", get(unavailable))
            .route("/api/memories/stats", get(unavailable))
            .route("/api/memories/{memory_id}", get(unavailable))
    }
}

async fn unavailable() -> (StatusCode, Json<Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"detail": "Memory service unavailable"})),
    )
}
