//! The internal caller: the service a native family uses to call the Python backend for
//! the caller of the inbound request it is serving.
//!
//! The principal comes only from the [`VerifiedCredential`] admission attached to the
//! inbound request, never from its headers and never from a `Caller` a family builds.
//! Family crates depend on gcore and not on gdaemon, so they cannot name or forge it.

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Response};
use gobby_core::admission::{InternalCall, InternalCallError, OutboundRequest};
use gobby_core::route_family::BoxFut;

use super::FrontDoorState;
use super::auth::KeyIdentity;

/// The exact credential material admission verified on an inbound request, attached to
/// its extensions beside the admission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedCredential {
    /// A resolved API key's identity.
    ApiKey(KeyIdentity),
    /// The class A `gobby_session` cookie value admission verified.
    BrowserCookie(String),
    /// The class B `gobby_session` cookie value admission verified.
    BrowserConfinedCookie(String),
    /// A verified agent or session bearer: the whole `Authorization` value, and the owner,
    /// project and session headers admission checked beside it.
    Bearer {
        /// The `Authorization` header value.
        authorization: HeaderValue,
        /// The bound owner, project and session headers.
        bound: HeaderMap,
    },
}

/// The [`InternalCall`] service over the front door's backend proxy client.
#[derive(Clone)]
pub struct InternalCaller {
    state: FrontDoorState,
}

impl InternalCaller {
    /// The internal caller sending to `state`'s backend target.
    pub fn new(state: FrontDoorState) -> Self {
        Self { state }
    }
}

impl InternalCall for InternalCaller {
    fn forward<'a>(
        &'a self,
        inbound: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        let _ = (&self.state, inbound, outbound);
        Box::pin(async { Err(InternalCallError::BadGateway("not implemented".into())) })
    }
}
