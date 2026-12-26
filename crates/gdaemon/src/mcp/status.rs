//! The direct HTTP MCP `status` tool.

use std::time::Instant;

use axum::body::Body;
use axum::http::{Response, request::Parts};
use gobby_core::admission::{self, Admission, Caller};
use serde_json::{Map, Value, json};

use super::intercept::sse;

/// Listener ports reported by the direct status tool.
#[derive(Clone, Copy)]
pub struct StatusPorts {
    pub http: u16,
    pub websocket: u16,
}

#[derive(Clone, Copy)]
pub(super) struct Status {
    pub ports: StatusPorts,
    pub started: Instant,
}

pub(super) fn serve(
    status: Option<Status>,
    parts: &Parts,
    id: &Value,
    session: &str,
    arguments: &Map<String, Value>,
) -> Response<Body> {
    let error = |text| {
        sse(
            id,
            session,
            json!({
                "content": [{"type": "text", "text": text}],
                "isError": true,
            }),
        )
    };
    if !matches!(
        admission::of(parts),
        Admission::Admitted(Caller::ApiKey { .. } | Caller::Browser { .. })
    ) {
        return error("Operator access required");
    }
    if !arguments.is_empty() {
        return error("The status tool takes no arguments");
    }
    let Some(status) = status else {
        return error("Daemon status unavailable");
    };
    let uptime = (status.started.elapsed().as_secs_f64() * 100.0).round_ties_even() / 100.0;
    let result = json!({
        "success": true,
        "running": true,
        "healthy": true,
        "http_port": status.ports.http,
        "websocket_port": status.ports.websocket,
        "uptime_seconds": uptime,
    });
    sse(
        id,
        session,
        json!({
            "content": [{"type": "text", "text": result.to_string()}],
            "structuredContent": result,
            "isError": false,
        }),
    )
}
