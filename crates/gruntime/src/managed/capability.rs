//! The run-scoped capability token a managed launch grant carries: Python's
//! `_issue_grant_capability` (runtime_grants/launch.py:149-183) over the token issuers of
//! utils/local_token.py (`issue_agent_api_token`, :160-187; `issue_tool_api_token`, :215-234;
//! `issue_maintenance_api_token`, :237-255; `_issue_managed_api_token`, :258-295).
//!
//! The token is `gobby-agent-v1.<payload>.<signature>`: the claims as
//! `json.dumps(sort_keys=True, separators=(",", ":"))`, URL-safe base64 without padding, and
//! the HMAC-SHA256 of `gobby-agent-v1.<payload>` under the signing key, encoded the same way.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gobby_core::capability_token::AGENT_TOKEN_VERSION;
use gobby_core::grant::{GrantBundle, PrincipalKind};
use gobby_core::json::{CANONICAL, Json, dumps};

use super::launch::LaunchError;
use crate::challenge::hmac_sha256;

/// Python's `AGENT_TOKEN_MAX_TTL_SECONDS` (local_token.py:129), the deadline
/// `rewrite_managed_grant_file` re-mints a launch token with (launch.py:112).
pub(super) const AGENT_TOKEN_MAX_TTL_SECONDS: f64 = 86_400.0;

/// Python's `_AGENT_TOKEN_TIMEOUT_GRACE_SECONDS` (local_token.py:130).
const AGENT_TOKEN_TIMEOUT_GRACE_SECONDS: i64 = 60;

/// `_issue_grant_capability`: a token whose kind and owner follow the grant's principal, valid
/// from `now` for `max(1, int(deadline_seconds))` seconds, plus the agent-run grace. A
/// `tool_chat` or `maintenance` principal gets its own kind; every other kind, `interactive`
/// included, takes Python's `else` arm and gets an `agent_run` token.
pub(super) fn issue_grant_capability(
    grant: &GrantBundle,
    signing_key: &[u8],
    deadline_seconds: f64,
    now: SystemTime,
) -> Result<String, LaunchError> {
    let ttl = python_int(deadline_seconds)?.max(1);
    let principal = &grant.principal;
    match principal.kind {
        PrincipalKind::ToolChat => {
            let (Some(execution), Some(session)) = (&principal.execution_id, &principal.session_id)
            else {
                return Err(LaunchError::MissingIdentity(
                    "tool_chat grant is missing execution or session identity",
                ));
            };
            issue(
                signing_key,
                &Claims {
                    owner: ("managed_execution_id", execution),
                    session_id: session,
                    project_id: &principal.project_id,
                    machine_id: &principal.machine_id,
                    kind: "tool_chat",
                },
                ttl,
                now,
            )
        }
        PrincipalKind::Maintenance => {
            let Some(execution) = &principal.execution_id else {
                return Err(LaunchError::MissingIdentity(
                    "maintenance grant is missing execution identity",
                ));
            };
            issue(
                signing_key,
                &Claims {
                    owner: ("managed_execution_id", execution),
                    session_id: execution,
                    project_id: &principal.project_id,
                    machine_id: &principal.machine_id,
                    kind: "maintenance",
                },
                ttl,
                now,
            )
        }
        PrincipalKind::AgentRun | PrincipalKind::Interactive => {
            let (Some(execution), Some(session)) = (&principal.execution_id, &principal.session_id)
            else {
                return Err(LaunchError::MissingIdentity(
                    "agent_run grant is missing execution or session identity",
                ));
            };
            // `issue_agent_api_token`: `math.ceil(timeout_seconds)` of an int is the int.
            let ttl = ttl
                .checked_add(AGENT_TOKEN_TIMEOUT_GRACE_SECONDS)
                .ok_or(LaunchError::Deadline)?;
            issue(
                signing_key,
                &Claims {
                    owner: ("agent_run_id", execution),
                    session_id: session,
                    project_id: &principal.project_id,
                    machine_id: &principal.machine_id,
                    kind: "agent_run",
                },
                ttl,
                now,
            )
        }
    }
}

/// The claims one `_issue_managed_api_token` call binds, without its clock.
struct Claims<'a> {
    owner: (&'static str, &'a str),
    session_id: &'a str,
    project_id: &'a str,
    machine_id: &'a str,
    kind: &'static str,
}

/// `_issue_managed_api_token` with its `owner_claim` and `kind` always set, as every launch
/// token has them. `iat` is `int(time.time())` of the caller's clock.
fn issue(
    signing_key: &[u8],
    claims: &Claims<'_>,
    ttl_seconds: i64,
    now: SystemTime,
) -> Result<String, LaunchError> {
    if signing_key.is_empty() {
        return Err(LaunchError::EmptySigningKey);
    }
    // Python falls back to `get_machine_id()` for an empty machine id (local_token.py:271);
    // a launch grant names its machine, so an empty one is refused here.
    if claims.machine_id.is_empty() {
        return Err(LaunchError::MissingIdentity(
            "capability tokens require a machine_id",
        ));
    }
    let iat = unix_seconds(now)?;
    let exp = iat.checked_add(ttl_seconds).ok_or(LaunchError::Deadline)?;
    let text = |value: &str| Json::Str(value.to_owned());
    let payload = Json::Object(vec![
        ("exp".to_owned(), Json::Int(exp.to_string())),
        ("iat".to_owned(), Json::Int(iat.to_string())),
        ("machine_id".to_owned(), text(claims.machine_id)),
        ("project_id".to_owned(), text(claims.project_id)),
        ("session_id".to_owned(), text(claims.session_id)),
        (claims.owner.0.to_owned(), text(claims.owner.1)),
        ("kind".to_owned(), text(claims.kind)),
    ]);
    let payload = dumps(&payload, CANONICAL).map_err(|_| LaunchError::Signing)?;
    let signed = format!(
        "{AGENT_TOKEN_VERSION}.{}",
        URL_SAFE_NO_PAD.encode(payload.as_bytes())
    );
    let signature =
        hmac_sha256(signing_key, signed.as_bytes()).map_err(|_| LaunchError::Signing)?;
    Ok(format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// Python's `int(value)` of a float: truncation toward zero. Python refuses NaN and the
/// infinities and has no upper bound; a value past `i64` is refused here.
fn python_int(value: f64) -> Result<i64, LaunchError> {
    let truncated = value.trunc();
    // `i64::MAX as f64` rounds up to 2^63, which is itself out of range.
    if !truncated.is_finite() || truncated >= i64::MAX as f64 || truncated < i64::MIN as f64 {
        return Err(LaunchError::Deadline);
    }
    Ok(truncated as i64)
}

/// `int(at.timestamp())` for an instant at or after the epoch; an earlier one is refused.
pub(super) fn unix_seconds(at: SystemTime) -> Result<i64, LaunchError> {
    let since = at
        .duration_since(UNIX_EPOCH)
        .map_err(|_| LaunchError::Clock)?;
    i64::try_from(since.as_secs()).map_err(|_| LaunchError::Clock)
}
