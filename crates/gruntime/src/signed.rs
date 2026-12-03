//! Signed requests for a spawned seat's restart and protected-run preflight (rulings R16, R24).
//!
//! The native twin of `src/gobby/runtime_grants/signed_request.py` and of
//! `AuthService.admit_signed_request` (auth_service.py:495-535). Not built yet: no nonce is
//! issued and no request is admitted.

use std::future::Future;
use std::time::Instant;

use axum::http::{HeaderMap, Method};
use gobby_core::capability_signing_key::CapabilitySigningKey;
use gobby_core::capability_token::TokenClaims;
use openssl::error::ErrorStack;

pub const PAYLOAD_HEADER: &str = "x-gobby-signed-payload";
pub const NONCE_HEADER: &str = "x-gobby-signed-nonce";
pub const MAC_HEADER: &str = "x-gobby-signed-mac";

/// One request as the route received it. `now` is Unix seconds, against which the capability's
/// expiry is read.
pub struct SignedRequest<'a> {
    pub method: &'a Method,
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub headers: &'a HeaderMap,
    pub body: &'a [u8],
    pub now: i64,
}

/// What `admit_signed_request` decides.
#[derive(Debug, PartialEq, Eq)]
pub enum SignedVerdict {
    Admitted(TokenClaims),
    /// The route takes no signed request: 401 `missing_auth`.
    NotSigned,
    /// The proof, the payload or the nonce does not hold: 401 `signed_request_rejected`.
    Rejected,
    /// The capability verifies and its owner is not live: 401 `run_inactive`.
    RunInactive,
}

/// Single-use nonces, each bound to the payload it was issued for and valid for 30 seconds.
pub struct SignedRequests;

impl SignedRequests {
    /// A store that reads its time from `clock`, which never goes back.
    pub fn new(_clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self
    }

    /// A fresh nonce for `payload`, or `None` when the store is full.
    pub fn issue(&self, _payload: &str) -> Result<Option<String>, ErrorStack> {
        Ok(None)
    }

    /// `admit_signed_request`, in Python's order.
    pub async fn admit<F, Fut>(
        &self,
        _request: &SignedRequest<'_>,
        _key: Option<&CapabilitySigningKey>,
        _live: F,
    ) -> Result<SignedVerdict, ErrorStack>
    where
        F: FnOnce(TokenClaims) -> Fut,
        Fut: Future<Output = bool>,
    {
        Ok(SignedVerdict::NotSigned)
    }
}

/// Every field a relay could change.
pub struct MacFields<'a> {
    pub operation: &'a str,
    pub method: &'a Method,
    pub path: &'a str,
    /// The raw query string.
    pub query: &'a str,
    pub body: &'a [u8],
    pub nonce: &'a str,
    pub payload: &'a str,
}

/// Python's `derive_signed_request_key`.
pub fn request_key(_signature: &[u8]) -> [u8; 32] {
    [0; 32]
}

/// Python's `signed_request_mac`, as lowercase hex.
pub fn request_mac(_key: &[u8], _fields: &MacFields<'_>) -> Result<String, ErrorStack> {
    Ok(String::new())
}

/// The process's one store, Python's `signed_request_nonces`.
pub fn requests() -> &'static SignedRequests {
    &SignedRequests
}

/// Record whether this process issues and spends the nonces.
pub fn set_native_owner(_native: bool) {}

/// Whether this process issues and spends the nonces. While it is false, Python does.
pub fn native_owner() -> bool {
    false
}
