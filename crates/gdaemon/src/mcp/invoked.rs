//! What a native dispatch made of one call, and the payloads of a failed one.

use gobby_core::mcp::ToolRegistry;
use serde_json::{Value, json};

use super::dispatch::CanonicalCall;
use super::preflight::Served;

/// What [`super::intercept::invoke`] made of one call.
pub(super) enum Invoked {
    /// The call reached the dispatch, and this is what it answered, success or not. The
    /// post-dispatch hook runs for it.
    Dispatched(Value),
    /// As [`Invoked::Dispatched`], for a handler that panicked. The answer names its panic text.
    Panicked(Value),
    /// Python's own argument check refused the call before the dispatch, so no metrics are
    /// recorded and no post-dispatch hook runs (tool_execution.py:520-543, 570-626).
    Refused(Value),
}

impl Invoked {
    /// This outcome of `call` as the route `served` may show it: the socket never names a
    /// panic text, every other route does, as Python.
    pub(super) fn shown_on(self, served: Served, call: &CanonicalCall) -> Self {
        match self {
            Self::Panicked(_) if served == Served::Socket => {
                Self::Panicked(without_result(&call.server, &call.tool))
            }
            Self::Dispatched(_) | Self::Panicked(_) | Self::Refused(_) => self,
        }
    }
}

/// The failure of a call whose task ended without a result.
pub(super) fn no_result(server: &str, tool: &str, error: &tokio::task::JoinError) -> Value {
    let error_class = if error.is_panic() {
        "panic"
    } else {
        "cancelled"
    };
    tracing::warn!(server, tool, error_class, "call ended without a result");
    without_result(server, tool)
}

/// The fixed failure of a call that has no result to answer with.
fn without_result(server: &str, tool: &str) -> Value {
    failed(
        server,
        tool,
        "EXECUTION_ERROR",
        "Tool call ended without a result".to_owned(),
    )
}

/// Python's schema guidance for an argument error (schema_guidance.py:68-96), with the
/// tool's input schema when the registry holds the tool.
pub(super) fn invalid_arguments(
    registry: &ToolRegistry,
    server: &str,
    tool: &str,
    message: String,
) -> Value {
    let schema = registry
        .tool(server, tool)
        .map(|registered| registered.input_schema().clone());
    let mut payload = json!({
        "success": false,
        "error": message,
        "error_code": "INVALID_ARGUMENTS",
        "validation_errors": [message],
        "server_name": server,
        "tool_name": tool,
        "hint": "Review the schema for the accepted arguments.",
    });
    if let (Some(schema), Value::Object(map)) = (schema, &mut payload) {
        map.insert("schema".into(), schema);
    }
    if let Value::Object(map) = &mut payload {
        map.insert("fallback_suggestions".into(), json!([]));
    }
    payload
}

/// Python's except-path payload for a tool call that raised.
pub(super) fn failed(server: &str, tool: &str, code: &str, error: String) -> Value {
    json!({
        "success": false,
        "error": error,
        "error_code": code,
        "server_name": server,
        "tool_name": tool,
        "fallback_suggestions": [],
    })
}
