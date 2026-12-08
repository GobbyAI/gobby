//! The embedding rows: `POST /api/embeddings`, `GET /api/embeddings/status` and
//! `GET /api/embeddings/doctor`. No family router mounts them until AI-1B.

use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, post};

use crate::AiState;
use crate::llm::status::{embedding_status, embeddings_doctor};

pub fn handlers(state: Arc<AiState>) -> Router {
    Router::new()
        .route("/api/embeddings", post(not_implemented))
        .route("/api/embeddings/status", get(embedding_status))
        .route("/api/embeddings/doctor", get(embeddings_doctor))
        .with_state(state)
}

async fn not_implemented() -> StatusCode {
    StatusCode::NOT_IMPLEMENTED
}
