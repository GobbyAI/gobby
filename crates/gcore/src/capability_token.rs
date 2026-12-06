//! Verifier for `gobby-agent-v1` capability tokens.
//!
//! A token is `gobby-agent-v1.<base64url payload>.<base64url HMAC-SHA256>`, signed with
//! the daemon's capability signing key over `gobby-agent-v1.<payload>`. Verification
//! names its refusal in Python's order: `invalid_token` for a bearer that is not a
//! capability at all, `signing_key_unavailable` when no key can check it,
//! `capability_invalid` when its signature or claims do not verify, and
//! `capability_expired` for a verified token at or past its expiry.

use hmac::{Hmac, KeyInit as _, Mac as _};
use serde_json::Value;
use sha2::Sha256;

use crate::capability_signing_key::{CapabilitySigningKey, SigningKeyUnavailable};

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
        match self {
            Self::InvalidToken => "invalid_token",
            Self::SigningKeyUnavailable => SigningKeyUnavailable::CODE,
            Self::CapabilityInvalid => "capability_invalid",
            Self::CapabilityExpired => "capability_expired",
        }
    }
}

/// Verify `token` under `key` at `now` (Unix seconds), or name why it is refused.
///
/// A token is expired at `now >= exp`, with no leeway and no check of `iat`.
pub fn classify_agent_token(
    token: &str,
    key: Option<&CapabilitySigningKey>,
    now: i64,
) -> Result<TokenClaims, TokenRefusal> {
    let claims = verify_claims(token, key)?;
    if now >= claims.exp {
        return Err(TokenRefusal::CapabilityExpired);
    }
    Ok(claims)
}

/// The claims of a token whose signature verifies and whose expiry has passed at `now`.
///
/// Only expired-token renewal reads this; any other token reads as `None`.
pub fn verify_expired_agent_token(
    token: &str,
    key: Option<&CapabilitySigningKey>,
    now: i64,
) -> Option<TokenClaims> {
    verify_claims(token, key)
        .ok()
        .filter(|claims| now >= claims.exp)
}

/// Verify the signature and claims of `token`, ignoring its expiry.
fn verify_claims(
    token: &str,
    key: Option<&CapabilitySigningKey>,
) -> Result<TokenClaims, TokenRefusal> {
    // Python splits on the first two dots only, so a dot inside the signature part stays
    // there and fails its decode or comparison.
    let mut parts = token.splitn(3, '.');
    let (Some(version), Some(encoded_payload), Some(encoded_signature)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return Err(TokenRefusal::InvalidToken);
    };
    if version != AGENT_TOKEN_VERSION {
        return Err(TokenRefusal::InvalidToken);
    }
    let key = key.ok_or(TokenRefusal::SigningKeyUnavailable)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes())
        .map_err(|_| TokenRefusal::SigningKeyUnavailable)?;
    // The MAC covers the payload part exactly as received, padding included.
    mac.update(version.as_bytes());
    mac.update(b".");
    mac.update(encoded_payload.as_bytes());
    let supplied = urlsafe_decode(encoded_signature).ok_or(TokenRefusal::CapabilityInvalid)?;
    mac.verify_slice(&supplied)
        .map_err(|_| TokenRefusal::CapabilityInvalid)?;
    let payload = urlsafe_decode(encoded_payload).ok_or(TokenRefusal::CapabilityInvalid)?;
    let raw: Value =
        serde_json::from_slice(&payload).map_err(|_| TokenRefusal::CapabilityInvalid)?;
    claims_from(&raw).ok_or(TokenRefusal::CapabilityInvalid)
}

/// The claims of a verified payload, checked as Python's `_verify_capability_claims` does.
fn claims_from(raw: &Value) -> Option<TokenClaims> {
    let raw = raw.as_object()?;
    // A JSON null owner claim still counts as present.
    let owner_claims: Vec<&Value> = ["agent_run_id", "managed_execution_id"]
        .into_iter()
        .filter_map(|name| raw.get(name))
        .collect();
    let kind = raw.get("kind").unwrap_or(&Value::Null);
    if kind.as_str() == Some(SESSION_TOKEN_KIND) {
        if !owner_claims.is_empty() {
            return None;
        }
    } else {
        let [owner] = owner_claims.as_slice() else {
            return None;
        };
        non_empty_str(owner)?;
    }
    let session_id = non_empty_str(raw.get("session_id")?)?;
    let project_id = non_empty_str(raw.get("project_id")?)?;
    let machine_id = non_empty_str(raw.get("machine_id")?)?;
    // A JSON float or boolean is not an integer claim. An integer outside `i64` cannot be
    // held and is refused.
    let iat = raw.get("iat")?.as_i64()?;
    let exp = raw.get("exp")?.as_i64()?;
    let kind = match kind {
        Value::Null => None,
        other => Some(non_empty_str(other)?),
    };
    let owned_str = |name: &str| raw.get(name).and_then(Value::as_str).map(str::to_owned);
    Some(TokenClaims {
        session_id,
        project_id,
        machine_id,
        iat,
        exp,
        agent_run_id: owned_str("agent_run_id"),
        managed_execution_id: owned_str("managed_execution_id"),
        kind,
    })
}

fn non_empty_str(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Decode a base64url part as Python's `_urlsafe_decode` does.
///
/// Python pads by the raw length, maps `-` and `_` onto the standard alphabet and
/// decodes without validation: `+` and `/` are accepted, other non-alphabet characters
/// are skipped, decoding stops once a quantum's padding is complete, and unused low bits
/// of the last character are ignored. A non-ASCII part, or one whose data characters do
/// not end on a quantum boundary, is refused.
pub fn urlsafe_decode(part: &str) -> Option<Vec<u8>> {
    if !part.is_ascii() {
        return None;
    }
    let padding = (4 - part.len() % 4) % 4;
    let mut decoded = Vec::with_capacity(part.len() / 4 * 3 + 3);
    let mut quad_position = 0usize;
    let mut left_bits = 0u32;
    let mut pads = 0usize;
    for byte in part.bytes().chain(std::iter::repeat_n(b'=', padding)) {
        if byte == b'=' {
            if quad_position >= 2 {
                pads += 1;
                if quad_position + pads >= 4 {
                    return Some(decoded);
                }
            }
            continue;
        }
        let Some(sextet) = sextet(byte) else {
            continue;
        };
        pads = 0;
        // Every pushed value is below 256, so each cast is lossless.
        match quad_position {
            0 => {
                quad_position = 1;
                left_bits = sextet;
            }
            1 => {
                quad_position = 2;
                decoded.push(((left_bits << 2) | (sextet >> 4)) as u8);
                left_bits = sextet & 0x0f;
            }
            2 => {
                quad_position = 3;
                decoded.push(((left_bits << 4) | (sextet >> 2)) as u8);
                left_bits = sextet & 0x03;
            }
            _ => {
                quad_position = 0;
                decoded.push(((left_bits << 6) | sextet) as u8);
                left_bits = 0;
            }
        }
    }
    (quad_position == 0).then_some(decoded)
}

fn sextet(byte: u8) -> Option<u32> {
    let value = match byte {
        b'A'..=b'Z' => byte - b'A',
        b'a'..=b'z' => byte - b'a' + 26,
        b'0'..=b'9' => byte - b'0' + 52,
        b'+' | b'-' => 62,
        b'/' | b'_' => 63,
        _ => return None,
    };
    Some(u32::from(value))
}

#[cfg(all(test, unix))]
#[path = "capability_token/tests.rs"]
mod tests;
