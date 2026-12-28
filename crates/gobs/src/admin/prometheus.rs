//! Bounded Prometheus scrape of the process registry and the retiring worker.

mod exposition;

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Method, Response, StatusCode, header, request::Parts};
use gobby_core::admission::{self, Admission, Caller, InternalCall, OutboundRequest, Refusal};

use super::{AdminState, PROMETHEUS};
use crate::MetricsOwner;

const REPLY_LIMIT: usize = 4 * 1024 * 1024;
const SCRAPE_TIMEOUT: Duration = Duration::from_millis(750);
const CONTENT_TYPE: HeaderValue =
    HeaderValue::from_static("text/plain; version=1.0.0; charset=utf-8");

pub(super) async fn serve(state: &AdminState, parts: &Parts) -> Response<Body> {
    if !matches!(
        admission::of(parts),
        Admission::Admitted(Caller::ApiKey { .. } | Caller::Browser { .. })
    ) {
        return Refusal::new(StatusCode::FORBIDDEN, Some("browser_route_forbidden"))
            .into_response();
    }
    let epoch = state.ctx.config_epoch();
    let enabled = [
        "telemetry.metrics_enabled",
        "telemetry.exporter.prometheus_enabled",
    ]
    .into_iter()
    .all(|key| {
        epoch
            .active_values
            .get(key)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true)
    });
    let mut body = String::new();
    if enabled {
        let mut metrics = exposition::native();
        if MetricsOwner::from_context(&state.ctx) == MetricsOwner::Python
            && let Some(internal) = state.ctx.extension::<Arc<dyn InternalCall>>()
        {
            match tokio::time::timeout(SCRAPE_TIMEOUT, scrape(internal.as_ref().as_ref(), parts))
                .await
            {
                Ok(Some(worker)) => metrics.merge(worker),
                _ => tracing::debug!(target: "gobby.obs", "Worker Prometheus scrape unavailable"),
            }
        }
        body = metrics.render();
    }
    let mut response = Response::new(Body::from(body));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, CONTENT_TYPE);
    response
}

async fn scrape(internal: &dyn InternalCall, parts: &Parts) -> Option<exposition::Families> {
    let response = internal
        .forward(
            parts,
            OutboundRequest {
                method: Method::GET,
                path: PROMETHEUS.to_owned(),
                query: None,
                headers: HeaderMap::new(),
                body: Body::empty(),
            },
        )
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = to_bytes(response.into_body(), REPLY_LIMIT).await.ok()?;
    exposition::parse(std::str::from_utf8(&bytes).ok()?)
}
