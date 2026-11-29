use axum::body::Body;
use axum::http::Response;

use super::bodies;

#[derive(Debug, Default)]
pub struct RestartGate {
    _stub: (),
}

#[derive(Debug)]
pub struct RestartTicket;

impl RestartGate {
    pub fn try_take(&self) -> Option<RestartTicket> {
        Some(RestartTicket)
    }
}

pub(super) fn restart() -> Response<Body> {
    bodies::not_implemented()
}
