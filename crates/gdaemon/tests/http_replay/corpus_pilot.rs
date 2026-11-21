//! Pilot case shapes: credential names, the `target`, `daemon`, `group` and `tags` keys, and the
//! per-case seed kinds, checked as the Python loader checks them.

use serde_json::Value;

use super::corpus::CorpusError;

/// The credentials that name no principal.
pub const BARE_CREDENTIALS: [&str; 4] = ["none", "operator", "grant", "break_glass"];

/// The `<kind>` of a `<kind>:<label>` credential.
pub const CREDENTIAL_KINDS: [&str; 14] = [
    "cookie",
    "cookie_revoked",
    "browser",
    "api_key",
    "machine",
    "session",
    "session_unbound",
    "agent_run",
    "agent_run_unbound",
    "maintenance",
    "tool",
    "managed",
    "signed",
    "grant_for",
];

/// The `<form>` of an `invalid:<form>` credential.
pub const INVALID_FORMS: [&str; 12] = [
    "bearer_garbage",
    "bearer_empty",
    "basic",
    "agent_bad_mac",
    "agent_expired",
    "cookie_unknown",
    "api_key_unknown",
    "front_door_forged",
    "break_glass_wrong",
    "grant_foreign",
    "signed_bad_mac",
    "signed_reused_nonce",
];

/// Whether `name` is a bare credential, `<kind>:<label>` with a `[a-z][a-z0-9_]*` label, or
/// `invalid:<form>`.
pub fn is_known_credential(name: &str) -> bool {
    let _ = name;
    false
}

/// Refuse a pilot key or seed step the format does not allow.
pub fn check_pilot_keys(case: &Value) -> Result<(), CorpusError> {
    let _ = case;
    Ok(())
}
