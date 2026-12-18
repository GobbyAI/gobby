//! Python `POST /api/skills/restore-defaults` over the host's embedded assets.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::routing::post;
use serde_json::json;

use super::{detail, json_response, refuse_unless_operator};
use crate::registry::Registry;

const RESTORE_DEFAULTS: &str = "/api/skills/restore-defaults";

pub(crate) type Asset = (&'static str, &'static [u8]);

/// Reads the host's configured size limit; called once per request.
pub(crate) type LimitReader = Box<dyn Fn() -> Option<usize> + Send + Sync>;

pub(crate) struct BundledDefaults {
    pub(crate) registry: Arc<Registry>,
    pub(crate) assets: Vec<Asset>,
    pub(crate) max_content_size: LimitReader,
}

pub(crate) fn claims(method: &Method, path: &str) -> bool {
    method == Method::POST && path == RESTORE_DEFAULTS
}

pub(crate) fn router<S: Clone + Send + Sync + 'static>(
    defaults: Arc<BundledDefaults>,
) -> Router<S> {
    Router::new()
        .route(RESTORE_DEFAULTS, post(serve))
        .with_state(defaults)
}

async fn serve(State(defaults): State<Arc<BundledDefaults>>, request: Request) -> Response {
    let (parts, _) = request.into_parts();
    if let Some(refusal) = refuse_unless_operator(&parts) {
        return refusal;
    }
    let limit = (defaults.max_content_size)();
    let outcome = defaults
        .registry
        .reconcile_bundled_skills(defaults.assets.iter().copied(), limit)
        .await;
    match outcome {
        Ok(report) => {
            defaults.registry.bulk_changed();
            json_response(
                StatusCode::OK,
                json!({
                    "success": true,
                    "synced": report.synced,
                    "updated": report.updated,
                    "skipped": report.skipped,
                    "orphaned": report.orphaned,
                    "purged_project_overrides": 0,
                    "requirements_updated": 0,
                    "errors": [],
                    "warnings": report.warnings,
                }),
            )
        }
        Err(error) => {
            tracing::warn!(target: "gobby.skills", class = error.class().as_str(),
                "restoring the bundled Skills defaults failed: {error}");
            let (status, body) = detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
            json_response(status, body)
        }
    }
}
