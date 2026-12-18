//! `POST /api/projects/{project_id}/verification/refresh`: refresh the verification section of
//! the project's checkout on this machine, as `gobby projects refresh-verification` does.

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Response, StatusCode};
use gobby_core::route_family::ProxiedCheck;
use serde_json::json;

use super::reply;
use crate::services::ProjectServices;

const SUFFIX: &str = "/verification/refresh";

/// The project id in a refresh path, or `None` for every other path.
pub(crate) fn project_in_path(path: &str) -> Option<&str> {
    path.strip_prefix(super::BELOW)?
        .strip_suffix(SUFFIX)
        .filter(|id| !id.is_empty() && !id.contains('/'))
}

pub(crate) async fn serve(
    _services: Option<&ProjectServices>,
    _parts: &Parts,
    _body: Body,
    _project: String,
) -> Response<Body> {
    reply(
        StatusCode::NOT_IMPLEMENTED,
        &json!({"detail": "not implemented"}),
    )
}

pub(crate) async fn check_proxied(
    _services: &ProjectServices,
    _parts: &Parts,
    _project: &str,
    _status: StatusCode,
    _response: &[u8],
) -> ProxiedCheck {
    ProxiedCheck::Skipped
}
