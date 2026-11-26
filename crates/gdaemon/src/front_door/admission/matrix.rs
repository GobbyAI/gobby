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

/// The matrix rows, in Python's order.
pub const AGENT_CAPABILITY_MATRIX: &[AgentRoute] = &[];

/// The first row that admits `method` on the decoded `path`, or `None` when the route is
/// outside agent capability.
pub fn capability_allows(method: &Method, path: &str) -> Option<&'static AgentRoute> {
    let _ = (method, path);
    None
}
