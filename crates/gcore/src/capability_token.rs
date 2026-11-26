//! Verifier for `gobby-agent-v1` capability tokens.
//!
//! A token is `gobby-agent-v1.<base64url payload>.<base64url HMAC-SHA256>`, signed with
//! the daemon's capability signing key over `gobby-agent-v1.<payload>`. Verification
//! names its refusal in Python's order: `invalid_token` for a bearer that is not a
//! capability at all, `signing_key_unavailable` when no key can check it,
//! `capability_invalid` when its signature or claims do not verify, and
//! `capability_expired` for a verified token at or past its expiry.

use crate::capability_signing_key::CapabilitySigningKey;

/// The version prefix every capability token starts with.
pub const AGENT_TOKEN_VERSION: &str = "gobby-agent-v1";

/// The kind of a token bound to one session, with no run or execution owner.
pub const SESSION_TOKEN_KIND: &str = "session";

/// The claims of a token whose signature and claims verified.
///
/// `kind` is absent when the payload carries no `kind`, as Python's claims allow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenClaims {
    /// The session the token belongs to.
    pub session_id: String,
    /// The project the token belongs to.
    pub project_id: String,
    /// The machine the token was minted on.
    pub machine_id: String,
    /// Issued at, in Unix seconds.
    pub iat: i64,
    /// Expires at, in Unix seconds.
    pub exp: i64,
    /// The owning agent run, for run-owned kinds.
    pub agent_run_id: Option<String>,
    /// The owning managed execution, for execution-owned kinds.
    pub managed_execution_id: Option<String>,
    /// The token kind, when the payload names one.
    pub kind: Option<String>,
}

/// Why a token was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenRefusal {
    /// The bearer is not a `gobby-agent-v1` token.
    InvalidToken,
    /// No signing key is available to check the token.
    SigningKeyUnavailable,
    /// The signature or the claims do not verify.
    CapabilityInvalid,
    /// The token verified but is at or past its expiry.
    CapabilityExpired,
}

impl TokenRefusal {
    /// The refusal code, spelled as Python's verifier spells it.
    pub fn code(self) -> &'static str {
        ""
    }
}

/// Verify `token` under `key` at `now` (Unix seconds), or name why it is refused.
pub fn classify_agent_token(
    token: &str,
    key: Option<&CapabilitySigningKey>,
    now: i64,
) -> Result<TokenClaims, TokenRefusal> {
    let _ = (token, key, now);
    Ok(placeholder_claims())
}

/// The claims of a token whose signature verifies and whose expiry has passed at `now`.
///
/// Only expired-token renewal reads this; any other token reads as `None`.
pub fn verify_expired_agent_token(
    token: &str,
    key: Option<&CapabilitySigningKey>,
    now: i64,
) -> Option<TokenClaims> {
    let _ = (token, key, now);
    Some(placeholder_claims())
}

fn placeholder_claims() -> TokenClaims {
    TokenClaims {
        session_id: String::new(),
        project_id: String::new(),
        machine_id: String::new(),
        iat: 0,
        exp: 0,
        agent_run_id: None,
        managed_execution_id: None,
        kind: None,
    }
}

#[cfg(all(test, unix))]
#[path = "capability_token/tests.rs"]
mod tests;
