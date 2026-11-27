//! Test-only minter for `gobby-agent-v1` capability tokens, and the signing key file the
//! daemon verifies them with.
//!
//! Production code never mints these tokens; Python's daemon does. Tests mint them here
//! to drive native admission and to prove that Python admits a Rust-minted token, so
//! the bytes must match Python's `_issue_managed_api_token` exactly: the payload is
//! `json.dumps(sort_keys=True, separators=(",", ":"))` with ASCII escaping, absent
//! optional claims are left out, and both parts are unpadded base64url.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// The version prefix of every capability token.
pub const AGENT_TOKEN_VERSION: &str = "gobby-agent-v1";

/// The claims a minted token carries. `None` claims are left out of the payload.
#[derive(Clone, Copy, Debug)]
pub struct AgentTokenClaims<'a> {
    /// The session the token belongs to.
    pub session_id: &'a str,
    /// The project the token belongs to.
    pub project_id: &'a str,
    /// The machine the token names.
    pub machine_id: &'a str,
    /// Issued at, in Unix seconds.
    pub iat: i64,
    /// Expires at, in Unix seconds.
    pub exp: i64,
    /// The owning agent run.
    pub agent_run_id: Option<&'a str>,
    /// The owning managed execution.
    pub managed_execution_id: Option<&'a str>,
    /// The token kind.
    pub kind: Option<&'a str>,
}

/// Mint a token for `claims`, signed with `signing_key`, byte-for-byte as Python does.
pub fn mint_agent_token(signing_key: &[u8], claims: &AgentTokenClaims<'_>) -> String {
    let mut payload: BTreeMap<&str, serde_json::Value> = BTreeMap::new();
    payload.insert("exp", claims.exp.into());
    payload.insert("iat", claims.iat.into());
    payload.insert("machine_id", claims.machine_id.into());
    payload.insert("project_id", claims.project_id.into());
    payload.insert("session_id", claims.session_id.into());
    for (name, value) in [
        ("agent_run_id", claims.agent_run_id),
        ("managed_execution_id", claims.managed_execution_id),
        ("kind", claims.kind),
    ] {
        if let Some(value) = value {
            payload.insert(name, value.into());
        }
    }
    // A BTreeMap serializes its keys in sorted order, and serde_json's compact form uses
    // Python's `(",", ":")` separators.
    let json = serde_json::to_string(&payload).expect("a map of strings and integers serializes");
    let signed = format!(
        "{AGENT_TOKEN_VERSION}.{}",
        URL_SAFE_NO_PAD.encode(ascii_escaped(&json))
    );
    let mut mac =
        Hmac::<Sha256>::new_from_slice(signing_key).expect("HMAC accepts a key of any length");
    mac.update(signed.as_bytes());
    let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    format!("{signed}.{signature}")
}

/// Mint a session-kind token, as Python's `issue_session_api_token` does at `iat`.
pub fn mint_session_token(
    signing_key: &[u8],
    session_id: &str,
    project_id: &str,
    machine_id: &str,
    iat: i64,
    ttl_seconds: i64,
) -> String {
    mint_agent_token(
        signing_key,
        &AgentTokenClaims {
            session_id,
            project_id,
            machine_id,
            iat,
            exp: iat + ttl_seconds,
            agent_run_id: None,
            managed_execution_id: None,
            kind: Some("session"),
        },
    )
}

/// The name of the capability signing key file inside a Gobby home.
pub const CAPABILITY_SIGNING_KEY_FILENAME: &str = "capability_signing_key";

/// Write `key` as the capability signing key of `gobby_home`, in the form the daemon's
/// reader admits: a regular file the current user owns, mode 0600, holding exactly the
/// 32 key bytes. An existing key file is replaced by a new inode, so a test can rotate
/// the key between requests.
#[cfg(unix)]
pub fn write_capability_signing_key(
    gobby_home: &std::path::Path,
    key: &[u8; 32],
) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let path = gobby_home.join(CAPABILITY_SIGNING_KEY_FILENAME);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(key)
}

/// Escape every non-ASCII character and DEL as `\uXXXX` UTF-16 units, as `json.dumps` does
/// by default. serde_json already escapes U+0000 to U+001F as `json.dumps` does, so DEL is
/// the one ASCII character left to escape. Such characters only appear inside JSON strings,
/// so this is safe on the serialized form.
fn ascii_escaped(json: &str) -> String {
    let mut escaped = String::with_capacity(json.len());
    for character in json.chars() {
        if character.is_ascii() && character != '\u{7f}' {
            escaped.push(character);
        } else {
            let mut units = [0u16; 2];
            for unit in character.encode_utf16(&mut units) {
                write!(escaped, "\\u{unit:04x}").expect("writing to a String cannot fail");
            }
        }
    }
    escaped
}
