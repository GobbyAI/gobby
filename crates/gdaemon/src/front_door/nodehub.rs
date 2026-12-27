use std::net::SocketAddr;

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use gobby_core::admission::{Admission, Caller};
use gobby_core::config::exact_key_default;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::nodes::{
    NativeRoutes, checkouts, code_index_warning, detection_manifests, internal_api,
};

use super::{FrontDoorState, request_path, ws};

const MANIFESTS: &str = "/api/nodes/detection-manifests";
const CHECKOUTS: &str = "/api/nodes/checkouts";
const CODE_INDEX_WARNING: &str = "/api/nodes/runs/code-index-warning";
const CHECKOUT_LIMIT: &str = "node_reports.max_request_bytes";
const MACHINE_HEADER: &str = "x-gobby-machine-id";

const fn claim(method: Method, path: &'static str) -> RouteClaim {
    RouteClaim {
        method: Some(method),
        path: PathMatch::Exact(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

static CLAIMS: [RouteClaim; 3] = [
    claim(Method::GET, MANIFESTS),
    claim(Method::POST, CHECKOUTS),
    claim(Method::POST, CODE_INDEX_WARNING),
];

pub(super) struct NodeHubFamily;

impl RouteFamily<FrontDoorState> for NodeHubFamily {
    fn name(&self) -> &'static str {
        "nodehub"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        &CLAIMS
    }

    fn claim_enabled(&self, state: &FrontDoorState) -> bool {
        !state.ws_listener && matches!(state.native, NativeRoutes::Hub(_))
    }

    fn serve_claim<'a>(
        &'a self,
        state: &'a FrontDoorState,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response>> {
        Box::pin(async move {
            if ws::is_upgrade(request.headers()) {
                return Ok(request);
            }
            Err(serve_request(state, request).await)
        })
    }
}

#[derive(Clone)]
struct ClientMachineHeaders(Vec<HeaderValue>);

pub(super) fn is_checkout(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == CHECKOUTS
}

/// The front door strips untrusted identity headers before binding a verified caller.
/// Keep the checkout header values separately so the handler can reject conflicts.
pub(super) fn remember_checkout_headers(request: &mut Request<Body>) {
    if request.headers().contains_key(MACHINE_HEADER)
        && is_checkout(request.method(), &request_path::of(request))
    {
        let supplied = request.headers().get_all(MACHINE_HEADER);
        // Two values suffice to reject any duplicate.
        let headers = supplied.iter().take(2).cloned().collect();
        request
            .extensions_mut()
            .insert(ClientMachineHeaders(headers));
    }
}

async fn serve_request(state: &FrontDoorState, mut request: Request<Body>) -> Response {
    let NativeRoutes::Hub(hub) = &state.native else {
        return internal_api::not_found();
    };
    // Only a verified API-key caller needs the local identity lookup.
    if !matches!(
        request.extensions().get::<Admission>(),
        Some(Admission::Admitted(Caller::ApiKey { .. }))
    ) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "node_identity_required"})),
        )
            .into_response();
    }
    let Some(home) = state.credential_home.clone() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(Ok(machine)) =
        tokio::task::spawn_blocking(move || read_machine_id_from_home(&home)).await
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(machine) = Uuid::parse_str(&machine) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let machine = machine.to_string();
    let pool = Some(hub.db.as_ref());
    match request.uri().path() {
        MANIFESTS => detection_manifests::serve(request.into_parts().0, &machine, pool).await,
        CODE_INDEX_WARNING => code_index_warning::serve(request, &machine, pool).await,
        CHECKOUTS => {
            let epoch = state.context.config_epoch();
            let Some(limit) = epoch
                .active_values
                .get(CHECKOUT_LIMIT)
                .or_else(|| exact_key_default(CHECKOUT_LIMIT))
                .and_then(Value::as_u64)
                .and_then(|limit| usize::try_from(limit).ok())
                .filter(|&limit| limit > 0)
            else {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            };
            let headers = request.extensions_mut().remove::<ClientMachineHeaders>();
            let headers = headers
                .as_ref()
                .map_or(&[][..], |headers| headers.0.as_slice());
            checkouts::serve(request, &machine, pool, limit, headers).await
        }
        _ => internal_api::not_found(),
    }
}
