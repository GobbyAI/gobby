//! Native caller admission: the verifiers whose answers become the per-request
//! [`gobby_core::admission::Admission`].
//!
//! [`attach`] computes the admission at the two native serving points: route-table
//! dispatch for a Native or Compare entry, before the family's `claims()`, and a claim
//! phase's after-authenticate claim, before `serve_claim`. Both run after `authenticate`,
//! so a resolved API key is already known. Proxied entries and unchecked claims never
//! reach it.
//!
//! The order is Python's (auth_service.py `authenticate` and `_legacy_rejection`): the
//! class B decision, then a resolved API key, then a bearer, then the class A
//! `gobby_session` cookie. Python's `AuthMiddleware` never authenticates its public paths,
//! so they read as `Unauthenticated` with no lookup. A request with no credential on a
//! protected prefix is refused with 401 `missing_auth`; anywhere else a missing or refused
//! credential reads as `Unauthenticated`, as the middleware passes it through.

pub mod agent;
pub mod browser;
pub mod confine;
pub mod cookie;
pub mod grant_route;
pub mod local;
pub mod matrix;
mod session_ref;

use axum::http::{Extensions, HeaderMap, Request, StatusCode};
use gobby_core::admission::{Admission, Caller, Refusal};

use super::FrontDoorState;
use super::auth::ResolvedKey;
use super::browser_testing::decided_confinement;
use super::request_path;
use browser::class_b_candidate;
use cookie::{bearer_scheme, class_a_candidate, verify_cookie};

/// Python's `_PROTECTED_PREFIXES`, matched with a `startswith` on the decoded path.
const PROTECTED_PREFIXES: [&str; 3] = ["/api/", "/mcp", "/memory"];

/// Python's `_PUBLIC_PATHS`, matched exactly.
const PUBLIC_PATHS: [&str; 7] = [
    "/",
    "/api/health",
    "/api/admin/startup-progress",
    "/api/runtime/handshake/challenge",
    "/api/runtime/signed-request/nonce",
    "/favicon.ico",
    "/logo.png",
];

/// Python's `_PUBLIC_PREFIXES`, matched on a segment boundary.
const PUBLIC_PREFIXES: [&str; 3] = ["/api/auth", "/api/comms/webhooks", "/assets"];

/// Whether `path` is under one of Python's protected prefixes.
pub(crate) fn is_protected(path: &str) -> bool {
    PROTECTED_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

/// Whether Python's middleware lets `path` through without authenticating it, for a
/// request that carries no class B cookie: sign-in, logout, and the public paths and
/// prefixes.
fn is_public(path: &str) -> bool {
    path == "/api/auth/sign-in"
        || path == "/api/auth/logout"
        || PUBLIC_PATHS.contains(&path)
        || PUBLIC_PREFIXES.iter().any(|prefix| {
            path.strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
}

/// Computes the request's admission and attaches it to its extensions. Returns the
/// refusal when the admission is `Rejected`, for the serving point to answer if the
/// request is claimed.
pub async fn attach<B>(state: &FrontDoorState, request: &mut Request<B>) -> Option<Refusal> {
    let admission = {
        let path = request_path::of(request);
        admission(state, &path, request.headers(), request.extensions()).await
    };
    let refusal = match &admission {
        Admission::Rejected(refusal) => Some(refusal.clone()),
        Admission::Admitted(_) | Admission::Unauthenticated => None,
    };
    request.extensions_mut().insert(admission);
    refusal
}

async fn admission(
    state: &FrontDoorState,
    path: &str,
    headers: &HeaderMap,
    extensions: &Extensions,
) -> Admission {
    if let Some(decided) = decided_confinement(extensions) {
        return match decided {
            Some(confinement) => Admission::Admitted(Caller::BrowserConfined(confinement.clone())),
            None => Admission::Unauthenticated,
        };
    }
    let candidate = class_b_candidate(headers, path);
    if !candidate && is_public(path) {
        return Admission::Unauthenticated;
    }
    let Some(decision) = credential(state, headers, extensions, candidate).await else {
        return if is_protected(path) {
            Admission::Rejected(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")))
        } else {
            Admission::Unauthenticated
        };
    };
    match decision {
        Admission::Rejected(_) if !is_protected(path) => Admission::Unauthenticated,
        decision => decision,
    }
}

/// The decision for the credential the request presents, or `None` when it presents none.
async fn credential(
    state: &FrontDoorState,
    headers: &HeaderMap,
    extensions: &Extensions,
    candidate: bool,
) -> Option<Admission> {
    if candidate {
        // A class B cookie the native decision did not admit is never read as another
        // credential: Python reads that cookie before anything else.
        return Some(Admission::Rejected(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("session_invalid"),
        )));
    }
    if let Some(ResolvedKey(identity)) = extensions.get::<ResolvedKey>() {
        return Some(Admission::Admitted(Caller::ApiKey {
            user_id: identity.user_id.clone(),
            machine_id: identity.machine_id.clone(),
            key_id: identity.key_id.clone(),
        }));
    }
    if bearer_scheme(headers) {
        // A bearer that is not a resolved API key is an agent token, which no native
        // verifier admits yet, so it is refused rather than read as any caller.
        return Some(Admission::Rejected(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("invalid_token"),
        )));
    }
    let token = class_a_candidate(headers)?;
    Some(verify_cookie(state.session_cookies.as_deref(), &token).await)
}
