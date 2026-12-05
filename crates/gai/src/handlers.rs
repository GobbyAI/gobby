//! The embedding rows: `POST /api/embeddings`, `GET /api/embeddings/status` and
//! `GET /api/embeddings/doctor`. No family router mounts them until AI-1B.

use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, post};

use crate::AiState;

pub fn handlers(state: Arc<AiState>) -> Router {
    Router::new()
        .route("/api/embeddings", post(not_implemented))
        .route("/api/embeddings/status", get(not_implemented))
        .route("/api/embeddings/doctor", get(not_implemented))
        .with_state(state)
}

async fn not_implemented() -> StatusCode {
    StatusCode::NOT_IMPLEMENTED
}
