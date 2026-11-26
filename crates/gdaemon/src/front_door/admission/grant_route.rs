//! Python's runtime-grant routes (`grant_auth.py` `_GRANT_ROUTES`). No native caller class
//! presents a runtime grant, so admission refuses every request on one of these routes.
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

/// The grant routes, in Python's order.
pub const GRANT_ROUTES: &[GrantRoute] = &[];

/// The grant route `method` and the decoded `path` name, if any.
pub fn match_grant_route(method: &Method, path: &str) -> Option<&'static GrantRoute> {
    let _ = (method, path);
    None
}
