use std::net::SocketAddr;

use axum::body::Body;
use axum::http::{HeaderMap, Response, request::Parts};

use super::ports::AdminLifecyclePorts;
use crate::front_door::FrontDoorState;

#[derive(Debug, PartialEq, Eq)]
pub enum Caller {
    ApiKey(HeaderMap),
    BreakGlass(String),
    Cookie(String),
    Signed,
    Managed,
}

pub async fn admit(
    _state: &FrontDoorState,
    _ports: &AdminLifecyclePorts,
    _parts: &Parts,
    _peer: SocketAddr,
    _body: Body,
) -> Result<Caller, Response<Body>> {
    Err(super::bodies::not_implemented())
}

pub fn session_cookie(_headers: &HeaderMap) -> Option<String> {
    None
}
