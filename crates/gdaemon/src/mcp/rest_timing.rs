//! Timing for a tool call on the REST call rows, whichever route serves it.
//!
//! The per-call budget times only a call that carries `x-gobby-call-id`. A caller that
//! sends none (the CLI) would leave a slow call untraceable, so the door times every call
//! it has read from its first look at the request, and logs the names, elapsed time,
//! status and route once the call takes [`SLOW`] or longer. Arguments, results, headers
//! and addresses never reach the line; the names are caller text, so they are logged
//! quoted and escaped.
//!
//! The route says what the time covers. `native`: the door dispatched the call and holds
//! the whole answer. `relay`: Python answered the whole request, timed until its response
//! head arrives; the body streams to the caller after that and is not timed.
//!
//! Two forwards happen before a call is read and stay untimed: the whole surface when the
//! native runtime is unavailable, and a request whose body broke mid-read. Neither names a
//! call the door has read.

use axum::body::Body;
use axum::http::Response;
use serde::Deserialize;
use serde_json::Value;
use tokio::time::Instant;

use super::request_budget::SLOW;

/// A call on the call or per-tool row, timed from the door's first look at it. It keeps
/// only the two names, never the request.
pub(super) struct RelayTiming {
    start: Instant,
    server: String,
    tool: String,
}

/// The call row's names; every other field of the body is skipped unread.
#[derive(Deserialize)]
struct Named {
    server_name: Option<Value>,
    tool_name: Option<Value>,
}

impl RelayTiming {
    /// The per-tool row names the call in its path; the call row in its body. A name that
    /// is absent or not a string, or a body that is not a JSON object, is logged as `-`.
    pub(super) fn new(start: Instant, path: &str, body: &[u8]) -> Self {
        let segments: Vec<&str> = path.split('/').collect();
        let (server, tool) = if let ["", "api", "mcp", server, "tools", tool] = segments[..] {
            (server.to_owned(), tool.to_owned())
        } else {
            // A derived struct also reads a sequence; only an object names the call.
            let object = body.trim_ascii_start().first() == Some(&b'{');
            let named: Option<Named> = object.then(|| serde_json::from_slice(body).ok()).flatten();
            let name =
                |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or("-").to_owned();
            (
                name(named.as_ref().and_then(|named| named.server_name.as_ref())),
                name(named.as_ref().and_then(|named| named.tool_name.as_ref())),
            )
        };
        Self {
            start,
            server,
            tool,
        }
    }
}

/// Logs a timed call that took [`SLOW`] or longer and hands its response back. `relayed`
/// says Python answered the whole request, timed to its response head; otherwise the door
/// dispatched it and holds the whole answer.
pub(super) fn finish(
    timing: Option<RelayTiming>,
    response: Response<Body>,
    relayed: bool,
) -> Response<Body> {
    let Some(timing) = timing else {
        return response;
    };
    let elapsed = timing.start.elapsed();
    if elapsed < SLOW {
        return response;
    }
    let route = if relayed { "relay" } else { "native" };
    tracing::info!(target: "gobby.mcp", server_name = ?timing.server, tool_name = ?timing.tool,
        relay_ms = elapsed.as_secs_f64() * 1000.0, status = response.status().as_u16(),
        route = %route, "MCP tool call relay timing");
    response
}
