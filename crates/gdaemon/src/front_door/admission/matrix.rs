//! Python's agent capability matrix (`auth_service.py` `_AGENT_CAPABILITY_MATRIX`): the
//! method and route pairs a `gobby-agent-v1` bearer may call, and whether each one binds
//! the caller's identity headers.
//!
//! A route template matches a path segment for segment, `*` matching exactly one segment.
//! The path is the decoded request path with its leading and trailing slashes stripped,
//! and a path with an empty segment matches no row. The first matching row wins.

use axum::http::Method;

/// One row of the matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentRoute {
    /// The HTTP method, uppercase.
    pub method: &'static str,
    /// The route template, `*` standing for one path segment.
    pub route: &'static str,
    /// True when the route requires the caller's project and session headers.
    pub bind_identity: bool,
}

const fn row(method: &'static str, route: &'static str, bind_identity: bool) -> AgentRoute {
    AgentRoute {
        method,
        route,
        bind_identity,
    }
}

/// The matrix rows, in Python's order.
pub const AGENT_CAPABILITY_MATRIX: &[AgentRoute] = &[
    row("POST", "/api/auth/sign-in-link", true),
    // MCP proxy discovery and execution.
    row("GET", "/api/mcp/servers", true),
    row("GET", "/api/mcp/status", true),
    row("GET", "/api/mcp/tools", true),
    row("GET", "/api/mcp/*/tools", true),
    row("POST", "/api/mcp/tools/schema", true),
    row("POST", "/api/mcp/tools/call", true),
    row("POST", "/api/mcp/tools/recommend", true),
    row("POST", "/api/mcp/tools/search", true),
    row("POST", "/api/mcp/*/tools/*", true),
    row("POST", "/api/mcp/bridge/ready", true),
    row("GET", "/api/mcp/bridge/tool-timeouts", false),
    // Session-scoped variables.
    row("POST", "/api/sessions/*/variables/get", true),
    row("POST", "/api/sessions/*/variables/set", true),
    // Hook execution.
    row("POST", "/api/hooks/execute", true),
    // Code-index graph lifecycle.
    row("POST", "/api/code-index/graph/clear", true),
    row("POST", "/api/code-index/graph/rebuild", true),
    row("POST", "/api/code-index/invalidate", true),
    // AI compute and capability probes.
    row("POST", "/api/embeddings", true),
    row("GET", "/api/embeddings/status", true),
    row("GET", "/api/embeddings/doctor", true),
    row("GET", "/api/llm/status", true),
    row("POST", "/api/llm/generate", true),
    row("POST", "/api/llm/chat/completions", true),
    row("GET", "/api/llm/vision/status", true),
    row("POST", "/api/llm/vision/extract", true),
    row("GET", "/api/voice/status", true),
    row("POST", "/api/voice/transcribe", true),
    row("GET", "/api/providers/models", false),
    row("POST", "/api/runtime/handshake", true),
    row("GET", "/api/runtime/config", true),
    // Read-only CLI listings.
    row("GET", "/api/comms/channels", false),
    row("GET", "/api/pipelines/definitions", false),
    row("GET", "/api/webhooks", false),
    row("GET", "/api/embeddings/switch/status", false),
    row("GET", "/api/memories/graph/counts", false),
    row("GET", "/api/memories/graph/rebuild/status", false),
    // Daemon activation; the routes themselves refuse every managed caller.
    row("POST", "/api/admin/shutdown", true),
    row("POST", "/api/admin/restart", true),
];

/// Rows for routes only the native daemon serves, which Python's table does not hold (ruling
/// R60). `POST /api/mcp/tools/cancel` is the gateway's cancel route
/// (`.gobby/plans/external-mcp-multiplexer.md`); it binds identity, so a caller cancels
/// only its own session's calls.
pub const NATIVE_ONLY_ROWS: &[AgentRoute] = &[row("POST", "/api/mcp/tools/cancel", true)];

/// The first row that admits `method` on the decoded `path`, Python's rows before the
/// native-only ones, or `None` when the route is outside agent capability.
pub fn capability_allows(method: &Method, path: &str) -> Option<&'static AgentRoute> {
    let method = method.as_str().to_ascii_uppercase();
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return None;
    }
    AGENT_CAPABILITY_MATRIX
        .iter()
        .chain(NATIVE_ONLY_ROWS)
        .find(|entry| entry.method == method && template_matches(entry.route, &segments))
}

/// Whether the route template `route` matches `segments` one for one.
fn template_matches(route: &str, segments: &[&str]) -> bool {
    let template: Vec<&str> = route.trim_matches('/').split('/').collect();
    template.len() == segments.len()
        && template
            .iter()
            .zip(segments)
            .all(|(part, segment)| *part == "*" || part == segment)
}
