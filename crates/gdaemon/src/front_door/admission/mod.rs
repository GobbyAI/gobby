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
//! class B decision, then the session-selector refusal, then a bound grant route's grant
//! branch ([`grant`]) or another grant route's refusal, then a resolved API key,
//! break-glass, a bearer and the class A `gobby_session` cookie.
//! Python's `AuthMiddleware` never authenticates its public paths,
//! so they read as `Unauthenticated` with no lookup. A request with no credential on a
//! protected prefix is refused with 401 `missing_auth`; anywhere else a missing or refused
//! credential reads as `Unauthenticated`, as the middleware passes it through.

pub mod agent;
pub mod browser;
pub(crate) mod config_patch_policy;
pub mod confine;
pub mod cookie;
pub mod grant;
pub mod grant_route;
pub mod local;
pub mod matrix;
pub(crate) mod signed_body;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Extensions, HeaderMap, Method, Request, StatusCode};
use gobby_core::admission::{
    Admission, BrowserScope, Caller, ObjectScope, Refusal, SignedOperation,
};
use gobby_core::capability_signing_key::read_capability_signing_key;
use gobby_runtime::signed::{self, SignedRequest, SignedVerdict};

use super::FrontDoorState;
use super::auth::ResolvedKey;
use super::browser_testing::{ObservedPeer, decided_confinement};
use super::internal_call::VerifiedCredential;
use super::{request_path, ws};
use crate::admin_lifecycle::admission::MAX_MANAGED_BODY;
use browser::class_b_candidate;
use cookie::{bearer_token, class_a_candidate, verify_cookie};
use grant_route::match_grant_route;
use local::{
    BreakGlassRequest, break_glass_admits, presents_machine_bearer, presents_session_selector,
    session_requires_bound_credential,
};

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

/// Python's signed-request headers (`SIGNED_PAYLOAD_HEADER`, `SIGNED_NONCE_HEADER`,
/// `SIGNED_MAC_HEADER`).
pub const SIGNED_HEADERS: [&str; 3] = [
    "x-gobby-signed-payload",
    "x-gobby-signed-nonce",
    "x-gobby-signed-mac",
];

/// Whether Python admits the request as a signed restart: `POST /api/admin/restart`
/// presenting any one of [`SIGNED_HEADERS`] (signed_request.py `signed_route_operation`
/// and `has_signed_headers`). The class B cookie check is the caller's.
pub fn is_signed_restart(method: &Method, path: &str, headers: &HeaderMap) -> bool {
    *method == Method::POST
        && path == crate::admin_lifecycle::RESTART_PATH
        && has_signed_headers(headers)
}

/// The operation Python's other signed route names.
const PROTECTED_RUNS_OPERATION: &str = "protected-runs";

/// Whether the request is a signed protected-runs read the front door proves: Python's
/// signed route presenting any one of [`SIGNED_HEADERS`], while the runtime-signed family
/// owns the signed-request store. Before that, the store's nonces are issued elsewhere, so
/// the request never reads as signed here. The class B cookie check is the caller's.
pub fn is_signed_protected_runs(method: &Method, path: &str, headers: &HeaderMap) -> bool {
    signed::native_owner()
        && signed::route_operation(method, path) == Some(PROTECTED_RUNS_OPERATION)
        && has_signed_headers(headers)
}

/// Whether admission reads the request as signed rather than by its other credentials.
pub fn is_signed(method: &Method, path: &str, headers: &HeaderMap) -> bool {
    is_signed_restart(method, path, headers) || is_signed_protected_runs(method, path, headers)
}

fn has_signed_headers(headers: &HeaderMap) -> bool {
    SIGNED_HEADERS
        .iter()
        .any(|name| headers.contains_key(*name))
}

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

/// Computes the request's admission and attaches it to its extensions, with the
/// credential it verified when it admitted a caller, and never otherwise. Returns the
/// refusal when the admission is `Rejected`, for the serving point to answer if the
/// request is claimed.
///
/// A signed protected-runs request the front door proves has its body read first, up to
/// [`MAX_MANAGED_BODY`], so the MAC binds it as Python's does. A body over the bound, or one
/// that cannot be read, is refused 401 `signed_request_rejected` before the proof, so its
/// nonce is unspent. Either way the body is left as it arrived, since the family has not yet
/// decided whether it claims the request, and one it does not claim is forwarded.
pub async fn attach(state: &FrontDoorState, request: &mut Request<Body>) -> Option<Refusal> {
    let signed_body = if signed_proof_due(request) {
        let Some(body) = signed_body::read_bounded(request.body_mut(), MAX_MANAGED_BODY).await
        else {
            let refusal = Refusal::new(StatusCode::UNAUTHORIZED, Some("signed_request_rejected"));
            return record(state, request, Admission::Rejected(refusal), None, true).await;
        };
        Some(body)
    } else {
        None
    };
    let (admission, operation) = {
        let path = request_path::of(request);
        let admission_request = AdmissionRequest {
            method: request.method(),
            path: &path,
            query: request.uri().query(),
            headers: request.headers(),
            extensions: request.extensions(),
            signed_body: signed_body.as_deref(),
        };
        let admission = admission(state, &admission_request).await;
        // Only the signed proof admits an agent on a signed protected-runs request: the
        // request never reaches the other credentials.
        let operation = (matches!(admission, Admission::Admitted(Caller::Agent(_)))
            && is_signed_protected_runs(request.method(), &path, request.headers()))
        .then_some(SignedOperation(PROTECTED_RUNS_OPERATION));
        (admission, operation)
    };
    if let Admission::Admitted(Caller::Agent(claims)) = &admission
        && request
            .extensions()
            .get::<gobby_runtime::NativeConfigPatch>()
            .is_some()
    {
        let decision = match state.context.serve_pool() {
            Some(pool) => {
                config_patch_policy::decide(&pool, &claims.session_id, &claims.project_id).await
            }
            None => gobby_runtime::ConfigPatchDecision::Unavailable,
        };
        request.extensions_mut().insert(decision);
    }
    record(state, request, admission, operation, signed_body.is_some()).await
}

/// Whether admission proves the request as a signed protected-runs read: the branch of
/// [`presented`] that calls [`prove_signed`], reached with no decided confinement and no
/// class B cookie.
fn signed_proof_due(request: &Request<Body>) -> bool {
    let path = request_path::of(request);
    decided_confinement(request.extensions()).is_none()
        && !class_b_candidate(request.headers(), &path)
        && is_signed_protected_runs(request.method(), &path, request.headers())
}

/// What proved an admitted caller, from which the issuer fact is derived. Only [`record`]
/// builds one, from the path that admitted the request, so the fact producer never takes a
/// credential read back from the request's extensions as proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallerProof {
    /// The credential the request presented, which admission verified.
    Credential(Sealed),
    /// A signed capability proved over the request: its MAC, its nonce spent once, then its
    /// run's liveness. Its claims name the caller, and no `Authorization` header is read, as
    /// in Python's `admit_signed_request` (src/gobby/servers/auth_service.py:501-545).
    SignedCapability(Sealed),
}

/// Seals [`CallerProof`]: its field is private to this module, so nothing else builds one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sealed(());

/// The two proofs, for unit tests of the fact producer, which never run admission.
#[cfg(test)]
impl CallerProof {
    pub(crate) const CREDENTIAL: Self = Self::Credential(Sealed(()));
    pub(crate) const SIGNED_CAPABILITY: Self = Self::SignedCapability(Sealed(()));
}

/// Attaches `admission`, its signed operation and the credential it verified to the
/// request's extensions, clearing any it does not carry, then the peer and issuer facts,
/// and returns its refusal. `signed_proof` says the admission came from the signed-body
/// branch, the only one that calls [`prove_signed`].
async fn record(
    state: &FrontDoorState,
    request: &mut Request<Body>,
    admission: Admission,
    operation: Option<SignedOperation>,
    signed_proof: bool,
) -> Option<Refusal> {
    let (refusal, credential, proof) = match &admission {
        Admission::Rejected(refusal) => (Some(refusal.clone()), None, None),
        Admission::Admitted(caller) => {
            // A signed capability is proved without reading `Authorization`, so a header the
            // request also carries is unverified and never attaches as a credential.
            let credential = operation
                .is_none()
                .then(|| VerifiedCredential::of(caller, request.headers(), request.extensions()))
                .flatten();
            let proof = if signed_proof {
                matches!(caller, Caller::Agent(_))
                    .then_some(CallerProof::SignedCapability(Sealed(())))
            } else {
                credential
                    .as_ref()
                    .map(|_| CallerProof::Credential(Sealed(())))
            };
            (None, credential, proof)
        }
        Admission::Unauthenticated => (None, None, None),
    };
    let extensions = request.extensions_mut();
    extensions.insert(admission);
    match operation {
        Some(operation) => extensions.insert(operation),
        None => extensions.remove::<SignedOperation>(),
    };
    match credential {
        Some(credential) => extensions.insert(credential),
        None => extensions.remove::<VerifiedCredential>(),
    };
    super::peer_identity::attach_facts(
        Arc::new(super::peer_identity::SystemTable),
        state.context.serve_pool(),
        request,
        proof,
    )
    .await;
    refusal
}

/// The refusal a caller confined to one project by a class B cookie meets on a route the
/// claiming family's `scope` does not serve it: no scope, a route the scope does not
/// name, or one it names as `Refuse`. A `ProjectSelector` route was already held to the
/// caller's selectors by the class B step, and an `Object` route serves only what the
/// family's object guard admits. Every other admission meets no refusal here.
pub fn scope_refusal(
    scope: Option<&dyn BrowserScope>,
    method: &Method,
    path: &str,
    extensions: &Extensions,
) -> Option<Refusal> {
    if !matches!(
        extensions.get::<Admission>(),
        Some(Admission::Admitted(Caller::BrowserConfined(_)))
    ) {
        return None;
    }
    match scope.and_then(|scope| scope.object_scope(method, path)) {
        Some(ObjectScope::ProjectSelector | ObjectScope::Object { .. }) => None,
        None | Some(ObjectScope::Refuse) => Some(Refusal::new(
            StatusCode::FORBIDDEN,
            Some("browser_route_forbidden"),
        )),
    }
}

/// The parts of a request admission reads.
struct AdmissionRequest<'a> {
    method: &'a Method,
    /// The decoded path.
    path: &'a str,
    /// The raw query, which a signed request's MAC binds.
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    extensions: &'a Extensions,
    /// The body a signed protected-runs request is proved over, spending its nonce, or
    /// `None` when it is not proved. Only the serving point proves; a refusal read for an
    /// unclaimed request leaves it unread.
    signed_body: Option<&'a [u8]>,
}

/// The refusal of a credential the request presents, or `None` when it presents none or
/// admission does not refuse it. The no-worker form answers a request no route claims
/// with this refusal before its 404, so a refused credential is refused there as Python
/// would refuse it, while a request with no credential still meets the 404. It reads the
/// request only, and takes it as `&mut`, as [`attach`] does, so that a request whose body
/// is not `Sync` can be held across the lookup's awaits.
pub async fn presented_refusal<B>(
    state: &FrontDoorState,
    request: &mut Request<B>,
) -> Option<Refusal> {
    let path = request_path::of(request);
    let request = AdmissionRequest {
        method: request.method(),
        path: &path,
        query: request.uri().query(),
        headers: request.headers(),
        extensions: request.extensions(),
        signed_body: None,
    };
    match presented(state, &request).await {
        Some(Admission::Rejected(refusal)) => Some(refusal),
        _ => None,
    }
}

async fn admission(state: &FrontDoorState, request: &AdmissionRequest<'_>) -> Admission {
    match presented(state, request).await {
        Some(decision) => decision,
        None if is_protected(request.path) => {
            Admission::Rejected(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")))
        }
        None => Admission::Unauthenticated,
    }
}

/// The admission of the credential the request presents, or `None` when it presents none.
async fn presented(state: &FrontDoorState, request: &AdmissionRequest<'_>) -> Option<Admission> {
    let AdmissionRequest {
        method,
        path,
        headers,
        extensions,
        ..
    } = *request;
    if let Some(decided) = decided_confinement(extensions) {
        return Some(match decided {
            Some(confinement) => Admission::Admitted(Caller::BrowserConfined(confinement.clone())),
            None => Admission::Unauthenticated,
        });
    }
    let candidate = class_b_candidate(headers, path);
    if !candidate && is_public(path) {
        return Some(Admission::Unauthenticated);
    }
    // Python admits a signed restart with `admit_signed_request` in place of `authenticate`
    // (middleware/auth.py:106-115). The claim verifies it and refuses it when it does not
    // verify, so admission defers it unread.
    if !candidate && is_signed_restart(method, path, headers) {
        return Some(Admission::Unauthenticated);
    }
    // A signed protected-runs read is admitted the same way, proved here over its body: the
    // MAC first, then its nonce spent once, then the capability's liveness. It never falls
    // through to another credential.
    if !candidate && is_signed_protected_runs(method, path, headers) {
        return Some(match request.signed_body {
            Some(body) => prove_signed(state, request, body).await,
            None => Admission::Unauthenticated,
        });
    }
    let decision = credential(state, request, candidate).await?;
    Some(match decision {
        Admission::Rejected(_) if !is_protected(path) => Admission::Unauthenticated,
        decision => decision,
    })
}

/// The decision for the credential the request presents, or `None` when it presents none.
async fn credential(
    state: &FrontDoorState,
    request: &AdmissionRequest<'_>,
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
    let key = request.extensions.get::<ResolvedKey>();
    let break_glass = presents_break_glass(state, request).await;
    // Neither a key, break-glass nor the machine key presented as a bearer that
    // authentication did not resolve names a session, so a session selector beside any of
    // them is refused before any other credential is read. The bootstrap file is read
    // only when a selector is present and neither of the others decided.
    if presents_session_selector(request.headers)
        && (key.is_some()
            || break_glass
            || presents_machine_bearer(&state.auth.bootstrap_path, request.headers).await)
    {
        return Some(Admission::Rejected(session_requires_bound_credential()));
    }
    // A grant route a family binds runs Python's grant branch (`grant`); any other grant
    // route keeps the legacy refusal below.
    if let Some(row) = grant::bound_row(state, request.method, request.path) {
        return Some(grant::admit(state, request, key, break_glass, row).await);
    }
    let legacy = legacy(state, request, key, break_glass).await;
    if match_grant_route(request.method, request.path).is_some() {
        return Some(Admission::Rejected(grant_refusal(legacy)));
    }
    legacy
}

/// Python's refusal on a grant route with no grant service: 401 `missing_auth` when the
/// credential itself is missing or refused, and 401 `missing_grant` otherwise. A lookup
/// that cannot be made keeps its own answer.
fn grant_refusal(legacy: Option<Admission>) -> Refusal {
    match legacy {
        Some(Admission::Admitted(_)) => {
            Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_grant"))
        }
        Some(Admission::Rejected(refusal)) if refusal.status == StatusCode::SERVICE_UNAVAILABLE => {
            refusal
        }
        _ => Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")),
    }
}

/// Whether the request is break-glass: the credential home is set, and the decision
/// reads the socket peer the front door observed, never a forwarding header. Only a request
/// that presents the header from a loopback peer, outside a WebSocket upgrade, reads the
/// credential file, and that read runs on the blocking pool, so a slow file never holds an
/// async worker, and an ineligible request is refused without waiting on that pool.
async fn presents_break_glass(state: &FrontDoorState, request: &AdmissionRequest<'_>) -> bool {
    let Some(home) = state.credential_home.clone() else {
        return false;
    };
    if !request.headers.contains_key(local::BREAK_GLASS_HEADER) {
        return false;
    }
    let peer = request
        .extensions
        .get::<ObservedPeer>()
        .map(|ObservedPeer(peer)| peer.ip());
    let websocket = ws::is_upgrade(request.headers);
    if !local::break_glass_eligible(peer, websocket) {
        return false;
    }
    let headers = request.headers.clone();
    tokio::task::spawn_blocking(move || {
        break_glass_admits(
            &home,
            &BreakGlassRequest {
                peer,
                websocket,
                headers: &headers,
            },
        )
    })
    .await
    .unwrap_or(false)
}

/// Python's legacy precedence: a resolved API key names the caller, then break-glass,
/// then a bearer, then the class A cookie.
async fn legacy(
    state: &FrontDoorState,
    request: &AdmissionRequest<'_>,
    key: Option<&ResolvedKey>,
    break_glass: bool,
) -> Option<Admission> {
    if let Some(ResolvedKey(identity)) = key {
        return Some(Admission::Admitted(Caller::ApiKey {
            user_id: identity.user_id.clone(),
            machine_id: identity.machine_id.clone(),
            key_id: identity.key_id.clone(),
        }));
    }
    if break_glass {
        return Some(Admission::Admitted(Caller::BreakGlass));
    }
    if let Some(token) = bearer_token(request.headers) {
        return Some(agent_bearer(state, request, token).await);
    }
    let token = class_a_candidate(request.headers)?;
    Some(verify_cookie(state.session_cookies.as_deref(), &token).await)
}

/// Python's `admit_signed_request` on the signed-request store the runtime-signed family's
/// nonce route issues from, with the MAC binding `body`. A request that does not verify, or
/// whose capability is not live, is refused 401 with its code; a store that cannot compute
/// the proof refuses 503 `lookup_unavailable`.
async fn prove_signed(
    state: &FrontDoorState,
    request: &AdmissionRequest<'_>,
    body: &[u8],
) -> Admission {
    let refused = |code| Admission::Rejected(Refusal::new(StatusCode::UNAUTHORIZED, Some(code)));
    // The key file is read on the blocking pool, so a slow file never holds an async worker.
    let key = match state.credential_home.clone() {
        Some(home) => tokio::task::spawn_blocking(move || read_capability_signing_key(&home).ok())
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let authority = state.agent_authority.clone();
    let verdict = signed::requests()
        .admit(
            &SignedRequest {
                method: request.method,
                path: request.path,
                query: request.query,
                headers: request.headers,
                body,
                now: unix_now(),
            },
            key.as_ref(),
            |claims| async move {
                let Some(authority) = authority else {
                    return false;
                };
                authority.liveness(&agent::agent_claims(claims)).await == Ok(true)
            },
        )
        .await;
    match verdict {
        Ok(SignedVerdict::Admitted(claims)) => {
            Admission::Admitted(Caller::Agent(agent::agent_claims(claims)))
        }
        Ok(SignedVerdict::NotSigned) => refused("missing_auth"),
        Ok(SignedVerdict::Rejected) => refused("signed_request_rejected"),
        Ok(SignedVerdict::RunInactive) => refused("run_inactive"),
        Err(_) => cookie::lookup_unavailable(),
    }
}

/// The admission for a bearer that is not a resolved API key, which Python reads as an
/// agent token: verified with the signing key in the credential home, then held to the
/// capability matrix, the liveness of its capability and its identity headers. The bearer
/// scheme with no credential after it is refused with `missing_auth`, as Python refuses it
/// before any token check. Without an agent authority or a credential home no token can
/// be checked, so every other bearer is refused with `invalid_token`.
async fn agent_bearer(
    state: &FrontDoorState,
    request: &AdmissionRequest<'_>,
    token: Option<String>,
) -> Admission {
    let Some(token) = token else {
        return Admission::Rejected(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")));
    };
    let (Some(authority), Some(home)) = (
        state.agent_authority.as_deref(),
        state.credential_home.as_deref(),
    ) else {
        return Admission::Rejected(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("invalid_token"),
        ));
    };
    let agent_request = agent::AgentRequest {
        method: request.method,
        path: request.path,
        headers: request.headers,
    };
    let native_config_patch = request
        .extensions
        .get::<gobby_runtime::NativeConfigPatch>()
        .is_some()
        && !request
            .headers
            .contains_key(gobby_core::grant::GRANT_HEADER);
    agent::classify_for_route(
        &token,
        home,
        unix_now(),
        authority,
        &agent_request,
        native_config_patch,
    )
    .await
}

/// The wall clock in Unix seconds, the clock Python checks a token's expiry against.
pub(crate) fn unix_now() -> i64 {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
}

// The fixtures write an owner-only credential file, which needs unix mode bits.
#[cfg(all(test, unix))]
mod tests;
