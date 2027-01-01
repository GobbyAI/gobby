//! The claim runner: the backend door's ordered pass over the native surfaces' claim rows.
//!
//! A request passes four claim phases in order. Each phase consults at most one claim,
//! the most specific row of that phase that its family's `claim_enabled` admits. A claim
//! that answers ends the request. A claim that passes hands the request to the next
//! phase. The refusal gate runs between the second phase and the third, while the runtime
//! is present. Authentication runs once: before the first claim that needs it, and before
//! the last phase. A request that no phase answers goes to the fallback, which splices
//! upgrades, answers the upgrade-only listener's plain requests, and dispatches the rest
//! through the routing table.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use axum::body::Body;
#[cfg(unix)]
use axum::http::StatusCode;
use axum::http::{Method, Request, Response};
use gobby_core::route_family::{Credential, Gate, Kind, PeerRule, RouteFamily};

use super::browser_testing::{self, Step};
#[cfg(unix)]
use super::health::{self, BackendState};
use super::routes::RouteTable;
use super::ws;
use super::{FrontDoorState, admission, auth, proxy, request_path};
#[cfg(unix)]
use crate::lifecycle::backend::BackendStatus;
use crate::mcp::{rest, surface::GatewaySurface};
use crate::nodes::internal_api;

/// What the claim runner decided for one backend-door request.
pub enum Flow {
    /// A claim answered the request.
    Answer(Response<Body>),
    /// No claim answered, so the request continues to the fallback.
    Continue(Request<Body>),
}

/// The gate and credential that select the rows of one phase.
type Phase = (Gate, Credential);

const BEFORE_REFUSAL_UNCHECKED: Phase = (Gate::BeforeRefusal, Credential::Unchecked);
const BEFORE_REFUSAL_AUTHENTICATED: Phase = (Gate::BeforeRefusal, Credential::AfterAuthenticate);
const AFTER_REFUSAL_UNCHECKED: Phase = (Gate::AfterRefusal, Credential::Unchecked);
const AFTER_REFUSAL_AUTHENTICATED: Phase = (Gate::AfterRefusal, Credential::AfterAuthenticate);

/// The claim phases in the order a request passes them.
pub(super) const PHASES: [Phase; 4] = [
    BEFORE_REFUSAL_UNCHECKED,
    BEFORE_REFUSAL_AUTHENTICATED,
    AFTER_REFUSAL_UNCHECKED,
    AFTER_REFUSAL_AUTHENTICATED,
];

/// Runs every claim phase for one backend-door request, in order. The state is the
/// request's own copy, so the backend state the refusal gate writes reaches the fallback.
pub async fn run_claims(
    table: &RouteTable,
    state: &mut FrontDoorState,
    peer: SocketAddr,
    request: Request<Body>,
) -> Flow {
    match claim_phases(table, state, peer, request).await {
        Ok(request) => Flow::Continue(request),
        Err(response) => Flow::Answer(*response),
    }
}

async fn claim_phases(
    table: &RouteTable,
    state: &mut FrontDoorState,
    peer: SocketAddr,
    request: Request<Body>,
) -> Result<Request<Body>, Box<Response<Body>>> {
    let mut authenticated = false;
    let request = serve_phase(
        table,
        state,
        peer,
        request,
        BEFORE_REFUSAL_UNCHECKED,
        &mut authenticated,
    )
    .await?;
    let request = serve_phase(
        table,
        state,
        peer,
        request,
        BEFORE_REFUSAL_AUTHENTICATED,
        &mut authenticated,
    )
    .await?;
    if let Some(response) = refusal_gate(state) {
        return Err(Box::new(response));
    }
    let request = serve_phase(
        table,
        state,
        peer,
        request,
        AFTER_REFUSAL_UNCHECKED,
        &mut authenticated,
    )
    .await?;
    let request = authenticate_once(state, request, &mut authenticated).await?;
    serve_phase(
        table,
        state,
        peer,
        request,
        AFTER_REFUSAL_AUTHENTICATED,
        &mut authenticated,
    )
    .await
}

/// Consults the one claim of `phase` that answers the request, if any. `Ok` passes the
/// request on; `Err` answers it.
async fn serve_phase(
    table: &RouteTable,
    state: &mut FrontDoorState,
    peer: SocketAddr,
    request: Request<Body>,
    phase: Phase,
    authenticated: &mut bool,
) -> Result<Request<Body>, Box<Response<Body>>> {
    let (gate, credential) = phase;
    let upgrade = ws::is_upgrade(request.headers());
    // An escaped slash misses the decoded per-tool template. Look up the claim on
    // the original segments solely to apply its admission before returning 404.
    let escaped_claimant = (phase == AFTER_REFUSAL_AUTHENTICATED
        && !upgrade
        && request.method() == Method::POST
        && rest::native_escaped_pipeline_path(state, request.uri()))
    .then(|| {
        table.claimant(
            state,
            request.method(),
            request.uri().path(),
            upgrade,
            gate,
            credential,
        )
    })
    .flatten()
    .filter(|(family, _)| family.name() == GatewaySurface.name());
    let escaped_pipeline = escaped_claimant.is_some();
    let Some((family, claim)) = escaped_claimant.or_else(|| {
        table.claimant(
            state,
            request.method(),
            &request_path::of(&request),
            upgrade,
            gate,
            credential,
        )
    }) else {
        return Ok(request);
    };
    if let Some(refusal) = super::worker_admission::hooks_refusal(
        state,
        family.name(),
        request.method(),
        request.uri().path(),
        request.headers(),
    ) {
        return Err(Box::new(refusal));
    }
    if !peer_admitted(claim.peer, peer.ip()) {
        return Err(Box::new(internal_api::not_found()));
    }
    let request = match browser_testing::step(state, request).await {
        Step::Proceed(request) => request,
        Step::Decline(_) if escaped_pipeline => return Err(Box::new(request_path::refused())),
        Step::Decline(request) => return Ok(request),
        Step::Answer(response) => return Err(Box::new(response)),
    };
    let request = if credential == Credential::AfterAuthenticate {
        let mut request = authenticate_once(state, request, authenticated).await?;
        // A refused admission answers a claimed request before its handler runs, except
        // on an upgrade-only claim, which just carries it: its handler owns WebSocket
        // admission and may hand the upgrade on to Python, whose HTTP middleware never
        // sees a WebSocket. A confined caller the family's browser scope does not serve
        // here is refused on every claim, upgrades included.
        if let Some(refusal) = admission::attach(state, &mut request).await {
            if claim.kind != Kind::UpgradeOnly {
                return Err(Box::new(refusal.into_response()));
            }
        } else if let Some(refusal) = admission::scope_refusal(
            family.browser_scope(),
            request.method(),
            &request_path::of(&request),
            request.extensions(),
        ) {
            return Err(Box::new(refusal.into_response()));
        }
        request
    } else {
        request
    };
    if escaped_pipeline {
        return Err(Box::new(rest::escaped_pipeline_not_found()));
    }
    // The handler reads the decoded path; a request it passes on gets its raw target back.
    let mut request = request_path::for_native(request);
    if upgrade {
        // The WebSocket transport dispatches the selected Native claims from this copy.
        request
            .extensions_mut()
            .insert(Arc::clone(table.websocket()));
    }
    let (mut parts, body) = family.serve_claim(state, peer, request).await?.into_parts();
    request_path::restore(&mut parts.uri, &mut parts.extensions);
    Ok(Request::from_parts(parts, body))
}

/// Whether a claim's peer rule admits the peer. The loopback test is the canonical one,
/// so an IPv4-mapped loopback address counts as loopback.
fn peer_admitted(rule: PeerRule, peer: IpAddr) -> bool {
    match rule {
        PeerRule::Any => true,
        PeerRule::LoopbackOnly => peer.to_canonical().is_loopback(),
    }
}

/// Authenticates the request the first time it is called and returns it unchanged after.
async fn authenticate_once(
    state: &FrontDoorState,
    mut request: Request<Body>,
    authenticated: &mut bool,
) -> Result<Request<Body>, Box<Response<Body>>> {
    if !*authenticated {
        state.auth.authenticate(&mut request).await?;
        *authenticated = true;
    }
    Ok(request)
}

/// Forwards a CORS preflight the front door does not own. Python's CORS layer answers every
/// preflight before routing and authentication, so no claim phase runs and nothing is
/// authenticated: only the identity and proof headers a client sent are removed, and
/// Authorization reaches Python unchanged. The refusal gate still runs, because a refused
/// backend has no Python to answer, and the upgrade-only listener still names the upgrade
/// it needs.
pub async fn forward_preflight(
    state: &FrontDoorState,
    mut request: Request<Body>,
) -> Response<Body> {
    let mut state = state.clone();
    if let Some(response) = refusal_gate(&mut state) {
        return response;
    }
    if state.ws_listener {
        return super::upgrade_required();
    }
    auth::strip_authenticated(request.headers_mut());
    proxy::forward(&state, request).await
}

/// The refusal and standby gate. While the runtime is present it records the backend
/// state on the request's state and answers 503 while the backend is refused or the
/// node is on standby.
#[cfg(unix)]
fn refusal_gate(state: &mut FrontDoorState) -> Option<Response<Body>> {
    let runtime = state.runtime.as_ref()?;
    let backend = runtime.backend.borrow().clone();
    state.backend_state = match &backend {
        BackendStatus::Starting { .. } => BackendState::Starting,
        _ => BackendState::Down,
    };
    let refusal = match backend {
        BackendStatus::Refused { reason } => Some(
            serde_json::json!({"error": "backend_refused", "status": "unavailable", "backend": {
                "state": "refused", "refusal": reason, "target": state.target.to_string()
            }}),
        ),
        _ if runtime.standby() => {
            let mut body = serde_json::json!({
                "error": "standby", "status": "unavailable", "state": "standby", "backend": {
                    "state": "standby", "target": state.target.to_string()
                }
            });
            if let Some(wait) = runtime.backend_wait.borrow().clone() {
                body["backend"]["wait"] = serde_json::json!(wait);
            }
            Some(body)
        }
        _ => None,
    };
    refusal.map(|body| health::json_response(StatusCode::SERVICE_UNAVAILABLE, body, true))
}

/// Without a runtime there is no refusal gate.
#[cfg(not(unix))]
fn refusal_gate(_state: &mut FrontDoorState) -> Option<Response<Body>> {
    None
}
