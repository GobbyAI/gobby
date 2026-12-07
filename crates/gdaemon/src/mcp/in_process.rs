//! The daemon's in-process dispatcher: a native family calls another family's tool through
//! the live `NativeTools` table, under a receipt the gateway minted for the verified
//! invocation it serves.
//!
//! Red stub: no receipt is minted and every call answers `SeamUnavailable`.
#![cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "the gateway binds the dispatcher in the next commit"
    )
)]

use std::sync::Weak;

use axum::http::request::Parts;
use gobby_core::admission::{DispatchAuthority, InProcessDispatch, InProcessDispatchError};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};

use super::authority::AuthorizedScope;
use super::intercept::NativeTools;

/// The dispatch authority of one verified invocation. Dropping it ends the invocation: the
/// carrier it lent out, and every clone of that carrier, stops authorizing.
pub(crate) struct BoundDispatch {
    authority: DispatchAuthority,
}

impl BoundDispatch {
    /// The carrier a nested call presents.
    pub(crate) fn authority(&self) -> &DispatchAuthority {
        &self.authority
    }
}

/// Mints the dispatch authority of the verified request `parts`, whose admission the
/// gateway authorized under `scope`.
pub(crate) fn bind_verified_dispatch(
    _parts: &Parts,
    _scope: &AuthorizedScope,
) -> Result<BoundDispatch, InProcessDispatchError> {
    Err(InProcessDispatchError::SeamUnavailable)
}

/// Mints the dispatch authority of daemon-owned execution authorized under `scope`.
pub(crate) fn bind_daemon_owned(
    _scope: AuthorizedScope,
) -> Result<BoundDispatch, InProcessDispatchError> {
    Err(InProcessDispatchError::SeamUnavailable)
}

/// The dispatcher over the daemon's `NativeTools` table.
pub(crate) struct NativeDispatch {
    _tools: Weak<NativeTools>,
}

impl NativeDispatch {
    /// A dispatcher over `tools`, which answers `SeamUnavailable` once they drop.
    pub(crate) fn new(tools: Weak<NativeTools>) -> Self {
        Self { _tools: tools }
    }
}

impl InProcessDispatch for NativeDispatch {
    fn call<'a>(
        &'a self,
        _server: &'a str,
        _tool: &'a str,
        _args: Map<String, Value>,
        _authority: &'a DispatchAuthority,
    ) -> BoxFut<'a, Result<Value, InProcessDispatchError>> {
        Box::pin(async { Err(InProcessDispatchError::SeamUnavailable) })
    }
}

#[cfg(test)]
#[path = "in_process/tests.rs"]
mod tests;
