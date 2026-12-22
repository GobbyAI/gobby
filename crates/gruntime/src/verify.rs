//! Compare a proxied handshake or managed challenge without issuing a second PostgreSQL
//! credential, and a proxied write against the state Python left.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::body::{Bytes, to_bytes};
use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::grant::presentation::{PresentationContext, Rejection, verify_static};
use gobby_core::grant::{
    GRANT_VERSION, GrantBundle, GrantPrincipal, MACHINE_HEADER, PostgresCapability, PrincipalKind,
    deployment_token,
};
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::ProxiedCheck;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::capabilities::capabilities_from_snapshot;
use crate::challenge::answer_managed;
use crate::config::active_state;
use crate::grant::{read_fence, unix_now};
use crate::handshake::{HandshakeRequest, ManagedIdentity, active_secrets, managed_identity};
use crate::managed::{CurrentBinding, current_binding};
use crate::secrets::SecretStore;
use crate::{HANDSHAKE_PATH, RuntimeState, claims_managed_challenge};
use crate::{preview, prompts, secret_routes};

const GENERATION: &str = "/grant/capabilities/postgres/credential_generation";

/// The lifetime of a grant Python's proxied handshake signs (`GRANT_TTL_SECONDS`,
/// src/gobby/runtime_grants/handshake.py:28). The response being checked is Python's, so its
/// expiry is bounded by Python's issuer, never by `runtime_grant_lifetime_seconds` (#27038).
const PYTHON_GRANT_TTL_SECONDS: i64 = 3600;

#[derive(Deserialize)]
struct HandshakeResponse {
    grant: GrantBundle,
    deployment_token: String,
    fencing_epoch: i64,
}

/// Whose grant a handshake answered.
enum Subject<'a> {
    Interactive,
    Managed {
        claims: &'a AgentClaims,
        identity: ManagedIdentity<'a>,
        /// The presented token's expiry; `None` for a renewal, whose token has expired.
        token_exp: Option<i64>,
    },
}

/// Checks Python's answer to a request the family claims (R29). Every check reads only, and a
/// reason is a pointer, never a value or a key of the answer.
pub(crate) async fn check(
    state: &Arc<RuntimeState>,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> ProxiedCheck {
    let checked = if claims_managed_challenge(parts) {
        check_challenge(state, parts, request, status, response).await
    } else if parts.method == Method::POST && parts.uri.path() == HANDSHAKE_PATH {
        check_handshake(state, parts, request, status, response).await
    } else if secret_routes::is_deletion(parts) {
        Ok(secret_routes::check_deleted(state, &parts.uri, status).await)
    } else if secret_routes::is_save(parts) {
        Ok(secret_routes::check_saved(state, parts, request, status, response).await)
    } else if prompts::is_write(parts) {
        Ok(prompts::check_proxied(state, parts, request, status, response).await)
    } else if preview::is_preview(parts) {
        Ok(preview::check_proxied(state, parts, request, status, response).await)
    } else {
        Ok(ProxiedCheck::Skipped)
    };
    checked.unwrap_or_else(|pointer| ProxiedCheck::Mismatch(pointer.to_owned()))
}

/// The managed challenge is a pure function of the request and the signing key, so Python's
/// answer must equal the native one.
async fn check_challenge(
    state: &Arc<RuntimeState>,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> Result<ProxiedCheck, &'static str> {
    let native = answer_managed(
        State(Arc::clone(state)),
        parts.headers.clone(),
        Bytes::copy_from_slice(request),
    )
    .await;
    if status != native.status() {
        return Err("/status");
    }
    let native = to_bytes(native.into_body(), usize::MAX)
        .await
        .map_err(|_| "/response")?;
    let expected: Value = serde_json::from_slice(&native).map_err(|_| "/response")?;
    let actual: Value = serde_json::from_slice(response).map_err(|_| "/response")?;
    for (key, pointer) in [
        ("proof", "/proof"),
        ("code", "/code"),
        ("error", "/error"),
        ("message", "/message"),
        ("detail", "/detail"),
    ] {
        if expected.get(key) != actual.get(key) {
            return Err(pointer);
        }
    }
    if expected != actual {
        return Err("/response");
    }
    Ok(ProxiedCheck::Verified)
}

async fn check_handshake(
    state: &RuntimeState,
    parts: &Parts,
    request: &[u8],
    status: StatusCode,
    response: &[u8],
) -> Result<ProxiedCheck, &'static str> {
    // Only an attached admission is read: a request the door never admitted is not checked.
    let (claims, token_exp) = match parts.extensions.get::<Admission>() {
        Some(Admission::Rejected(refusal)) => {
            return refused(status, response, refusal.status, refusal.code);
        }
        Some(Admission::Admitted(Caller::ApiKey { .. })) => {
            return match &state.pool {
                Some(pool) if status == StatusCode::OK => {
                    verify(state, pool, parts, request, response, Subject::Interactive).await
                }
                // Without a pool there is no published state to recompute the grant from.
                _ => Ok(ProxiedCheck::Skipped),
            };
        }
        Some(Admission::Admitted(Caller::Agent(claims))) => (claims, Some(claims.exp)),
        Some(Admission::Admitted(Caller::AgentRenewal(claims))) => (claims, None),
        _ => return Ok(ProxiedCheck::Skipped),
    };
    let Ok(body) = serde_json::from_slice::<HandshakeRequest>(request) else {
        return refused(status, response, StatusCode::UNPROCESSABLE_ENTITY, None);
    };
    let forbidden = StatusCode::FORBIDDEN;
    let Ok(identity) = managed_identity(claims, &body) else {
        return refused(status, response, forbidden, Some("claims_mismatch"));
    };
    if status != StatusCode::OK {
        return refused(
            status,
            response,
            forbidden,
            Some("credential_issuance_failed"),
        );
    }
    // The checks above read no database. Those of a grant do.
    let Some(pool) = &state.pool else {
        return Ok(ProxiedCheck::Skipped);
    };
    let subject = Subject::Managed {
        claims,
        identity,
        token_exp,
    };
    verify(state, pool, parts, request, response, subject).await
}

/// A refusal is compared by its status and code.
fn refused(
    status: StatusCode,
    response: &[u8],
    expected_status: StatusCode,
    expected_code: Option<&str>,
) -> Result<ProxiedCheck, &'static str> {
    if status != expected_status {
        return Err("/status");
    }
    let response: Value = serde_json::from_slice(response).map_err(|_| "/response")?;
    if response.get("code") != expected_code.map(Value::from).as_ref() {
        return Err("/code");
    }
    Ok(ProxiedCheck::Verified)
}

async fn verify(
    state: &RuntimeState,
    pool: &Arc<Pool>,
    parts: &Parts,
    request: &[u8],
    response: &[u8],
    subject: Subject<'_>,
) -> Result<ProxiedCheck, &'static str> {
    let token = deployment_token(&state.home);
    // Read one published snapshot before checking the grant. A revision move means
    // its original capabilities can no longer be recomputed from the active row. An
    // interactive check then skips at once, and a managed one after its other checks (R29).
    let active = active_state(pool, &token)
        .await
        .map_err(|_| "/grant/config_revision")?
        .ok_or("/grant/config_revision")?;
    let reply: HandshakeResponse = serde_json::from_slice(response).map_err(|_| "/response")?;
    let grant = &reply.grant;
    let moved = active.revision != grant.config_revision;
    if moved && matches!(subject, Subject::Interactive) {
        return Ok(ProxiedCheck::Skipped);
    }
    let request: HandshakeRequest = serde_json::from_slice(request).map_err(|_| "/request")?;
    let fence = read_fence(pool, &token)
        .await
        .map_err(|_| "/grant/deployment")?
        .ok_or("/grant/deployment")?;
    let context = PresentationContext {
        token: &token,
        fencing_epoch: fence.epoch,
        signing_secret: fence.secret.as_bytes(),
    };
    verify_static(grant, &context, unix_now()).map_err(|rejection| match rejection {
        Rejection::InvalidSignature => "/grant/signature",
        Rejection::InvalidChecksum => "/grant/payload_checksum",
        Rejection::WrongDeployment => "/grant/deployment/token",
        Rejection::WrongSchema => "/grant/schema_identity",
        Rejection::WrongApiContract if grant.version != GRANT_VERSION => "/grant/version",
        Rejection::WrongApiContract => "/grant/api_contract",
        Rejection::StaleEpoch => "/grant/deployment/fencing_epoch",
        Rejection::Expired => "/grant/expires_at",
        _ => "/grant",
    })?;
    if reply.deployment_token != grant.deployment.token {
        return Err("/deployment_token");
    }
    if reply.fencing_epoch != grant.deployment.fencing_epoch {
        return Err("/fencing_epoch");
    }
    let mut expires_by = grant.issued_at.checked_add(PYTHON_GRANT_TTL_SECONDS);
    let (expected, generation) = match subject {
        Subject::Interactive => (interactive_principal(parts, request)?, None),
        Subject::Managed {
            claims,
            identity,
            token_exp,
        } => {
            let binding = binding(state, pool, identity.execution)
                .await
                .ok_or(GENERATION)?;
            // Python's lifetime is `max(1, exp - now)` at least.
            if let Some(exp) = token_exp {
                let limit = exp.max(grant.issued_at.saturating_add(1));
                expires_by = expires_by.map(|by| by.min(limit));
            }
            let maintenance = identity.kind == PrincipalKind::Maintenance;
            let principal = GrantPrincipal {
                kind: identity.kind,
                machine_id: claims.machine_id.clone(),
                project_id: claims.project_id.clone(),
                execution_id: Some(identity.execution.to_owned()),
                session_id: (!maintenance).then(|| claims.session_id.clone()),
                code_overlay_project_id: binding
                    .code_overlay_project_id
                    .filter(|_| maintenance)
                    .map(|overlay| overlay.to_string()),
            };
            (principal, Some(i64::from(binding.credential_generation)))
        }
    };
    if let Some(pointer) = first_difference(
        &serde_json::to_value(expected).map_err(|_| "/grant/principal")?,
        &serde_json::to_value(&grant.principal).map_err(|_| "/grant/principal")?,
        "/grant/principal".to_owned(),
    ) {
        return Ok(ProxiedCheck::Mismatch(pointer));
    }
    if expires_by.is_none_or(|limit| grant.expires_at > limit) {
        return Err("/grant/expires_at");
    }
    match &grant.capabilities.postgres {
        PostgresCapability::Direct { valid_until, .. } if grant.expires_at <= *valid_until => {}
        PostgresCapability::Direct { .. } => return Err("/grant/expires_at"),
        _ => return Err("/grant/capabilities/postgres/valid_until"),
    }
    if generation.is_some() && grant.credential_generation() != generation {
        return Err(GENERATION);
    }
    if moved {
        return Ok(ProxiedCheck::Skipped);
    }
    let store = SecretStore::new(pool.clone(), state.home.clone());
    let secrets = active_secrets(&store, &token, &active)
        .await
        .map_err(|_| "/grant/capabilities")?;
    // Reuse only the issued PostgreSQL capability: recomputing it would create
    // another credential. All other capabilities come from the published state.
    let expected = capabilities_from_snapshot(
        &active.document.active_values,
        &secrets,
        grant.capabilities.postgres.clone(),
    );
    let pointer = first_difference(
        &serde_json::to_value(expected).map_err(|_| "/grant/capabilities")?,
        &serde_json::to_value(&grant.capabilities).map_err(|_| "/grant/capabilities")?,
        "/grant/capabilities".to_owned(),
    );
    Ok(pointer.map_or(ProxiedCheck::Verified, ProxiedCheck::Mismatch))
}

fn interactive_principal(
    parts: &Parts,
    request: HandshakeRequest,
) -> Result<GrantPrincipal, &'static str> {
    let machine = parts
        .headers
        .get(MACHINE_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or("/grant/principal/machine_id")?;
    Ok(GrantPrincipal {
        kind: PrincipalKind::Interactive,
        machine_id: machine.to_owned(),
        project_id: request.project_id,
        execution_id: None,
        session_id: request.session_id,
        code_overlay_project_id: request
            .code_overlay_project_id
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()
            .map_err(|_| "/request")?
            .map(|overlay| overlay.to_string()),
    })
}

/// The execution's one current binding on this machine.
async fn binding(state: &RuntimeState, pool: &Pool, execution: &str) -> Option<CurrentBinding> {
    let machine = read_machine_id_from_home(&state.home).ok()?;
    let machine = Uuid::parse_str(machine.trim()).ok()?;
    let execution = Uuid::parse_str(execution).ok()?;
    current_binding(pool, machine, execution).await.ok()?
}

// Mirrors compare's pointer-only JSON traversal. The grant checks pass typed grant
// fields, so neither arbitrary response keys nor credential values enter the
// diagnostic; the preview check reports a member only Python answered at its object.
pub(crate) fn first_difference(
    expected: &Value,
    actual: &Value,
    pointer: String,
) -> Option<String> {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            let keys: BTreeSet<&String> = expected.keys().chain(actual.keys()).collect();
            keys.into_iter().find_map(|key| {
                let escaped = key.replace('~', "~0").replace('/', "~1");
                let pointer = format!("{pointer}/{escaped}");
                match (expected.get(key), actual.get(key)) {
                    (Some(expected), Some(actual)) => first_difference(expected, actual, pointer),
                    _ => Some(pointer),
                }
            })
        }
        (Value::Array(expected), Value::Array(actual)) => (0..expected.len().max(actual.len()))
            .find_map(|index| {
                let pointer = format!("{pointer}/{index}");
                match (expected.get(index), actual.get(index)) {
                    (Some(expected), Some(actual)) => first_difference(expected, actual, pointer),
                    _ => Some(pointer),
                }
            }),
        _ => (expected != actual).then_some(pointer),
    }
}
