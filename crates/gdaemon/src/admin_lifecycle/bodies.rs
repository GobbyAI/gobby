use axum::body::Body;
use axum::http::{Response, StatusCode};

pub const LOGIN_GUIDANCE: &str = "Authentication required. CLI clients need an API key in bootstrap.yaml and gdaemon (run 'gobby auth login'). Browsers: log in.";
pub const MANAGED_ACTIVATION_REFUSED: &str = "managed_activation_refused: managed callers may not stop, start, restart or cut over the daemon unless their definition holds activate_daemon; activation follows the configured owner";

pub(crate) fn not_implemented() -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
    response
}
