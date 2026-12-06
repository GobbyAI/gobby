//! Python's runtime-grant routes (`grant_auth.py` `_GRANT_ROUTES`). A family binds one of
//! them through `RouteFamily::grant_requirements`, and only a route in this table may be
//! bound ([`super::grant::GrantTable::build`]). Admission refuses every request on a route no
//! family binds.
//!
//! A route matches a path segment for segment. The path is the decoded request path with
//! its leading and trailing slashes stripped, and a path with an empty segment matches no
//! route. The method is compared uppercased.

use axum::http::Method;

/// One runtime-grant route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GrantRoute {
    /// The HTTP method, uppercase.
    pub method: &'static str,
    /// The route path.
    pub route: &'static str,
}

const fn grant(method: &'static str, route: &'static str) -> GrantRoute {
    GrantRoute { method, route }
}

/// The grant routes, in Python's order.
pub const GRANT_ROUTES: &[GrantRoute] = &[
    grant("POST", "/api/embeddings"),
    grant("GET", "/api/embeddings/status"),
    grant("GET", "/api/embeddings/doctor"),
    grant("GET", "/api/llm/status"),
    grant("POST", "/api/llm/generate"),
    grant("POST", "/api/llm/chat/completions"),
    grant("GET", "/api/voice/status"),
    grant("POST", "/api/voice/transcribe"),
    grant("POST", "/api/code-index/graph/clear"),
    grant("POST", "/api/code-index/graph/rebuild"),
    grant("POST", "/api/code-index/invalidate"),
];

/// The grant route `method` and the decoded `path` name, if any.
pub fn match_grant_route(method: &Method, path: &str) -> Option<&'static GrantRoute> {
    // `path.strip("/").split("/")`, refused when any segment is empty.
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return None;
    }
    let method = method.as_str().to_ascii_uppercase();
    GRANT_ROUTES.iter().find(|entry| {
        entry.method == method && {
            let template: Vec<&str> = entry.route.trim_matches('/').split('/').collect();
            template.len() == segments.len()
                && template
                    .iter()
                    .zip(&segments)
                    .all(|(part, segment)| *part == "*" || part == segment)
        }
    })
}
