//! Webhook ingress bound to the generation each request captured.

use std::sync::Arc;
use std::time::SystemTime;

use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use gobby_comms::polling::InboundSink;
use gobby_comms::teams_webhook::TeamsKeySource;
use gobby_core::family::ConfigEpoch;
use serde_json::json;
use tokio::sync::watch;

use super::CommsActivation;
use super::providers::ProviderAdapters;

const NOT_COMPOSED: &str = "provider composition is not composed";

/// The provider webhook router over `activation`, delivering admitted requests to `sink`,
/// with the given Teams key source and clock. The daemon passes the composed real sink.
pub fn compose_ingress(
    _activation: &CommsActivation,
    _providers: &Arc<ProviderAdapters>,
    _sink: Arc<dyn InboundSink>,
    _config: watch::Receiver<ConfigEpoch>,
    _keys: Arc<dyn TeamsKeySource>,
    _clock: fn() -> SystemTime,
) -> Router {
    Router::new().fallback(|| async {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "detail": NOT_COMPOSED })),
        )
            .into_response()
    })
}
