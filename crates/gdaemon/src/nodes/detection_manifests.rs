//! Dormant hub response for node detection manifests.

use axum::Json;
use axum::http::header::{ETAG, IF_NONE_MATCH};
use axum::http::{StatusCode, request::Parts};
use axum::response::{IntoResponse, Response};
use gobby_core::admission::{self, Admission, Caller};
use gobby_core::postgres_pool::Pool;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::node_commands::{DetectionManifestEntry, DetectionManifestsResult};

/// The front door must bind admission before calling this handler.
pub async fn serve(parts: Parts, hub_machine: &str, pool: Option<&Pool>) -> Response {
    let machine = match admission::of(&parts) {
        Admission::Admitted(Caller::ApiKey { machine_id, .. }) if !machine_id.is_empty() => {
            machine_id
        }
        _ => return forbidden("node_identity_required"),
    };
    if machine == hub_machine {
        return forbidden("machine_is_local");
    }
    let Some(pool) = pool else {
        return internal_error();
    };
    let Ok(manifests) = read_manifests(pool).await else {
        return internal_error();
    };

    let mut digest = Sha256::new();
    for entry in &manifests {
        let content_hash = Sha256::digest(entry.content.as_bytes());
        digest.update(format!("{}\n{content_hash:x}\n", entry.provider_id));
    }
    let etag = format!("\"{:x}\"", digest.finalize());
    let unchanged = parts.headers.get(IF_NONE_MATCH).is_some_and(|value| {
        // The Python route reads header bytes as Latin-1 before splitting and trimming.
        let requested: String = value.as_bytes().iter().copied().map(char::from).collect();
        requested.split(',').any(|tag| tag.trim() == etag)
    });
    if unchanged {
        return (StatusCode::NOT_MODIFIED, [(ETAG, etag)], ()).into_response();
    }
    ([(ETAG, etag)], Json(DetectionManifestsResult { manifests })).into_response()
}

async fn read_manifests(pool: &Pool) -> anyhow::Result<Vec<DetectionManifestEntry>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            "SELECT provider_id, content FROM detection_manifests ORDER BY provider_id",
            &[],
        )
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok(DetectionManifestEntry {
                provider_id: row.try_get(0)?,
                content: row.try_get(1)?,
            })
        })
        .collect()
}

fn forbidden(detail: &'static str) -> Response {
    (StatusCode::FORBIDDEN, Json(json!({ "detail": detail }))).into_response()
}

fn internal_error() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
}
