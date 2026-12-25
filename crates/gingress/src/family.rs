//! The Hooks route family: `POST /api/hooks/execute`,
//! `POST /api/hooks/codex-thread-credential`, and the node routes
//! `POST /api/nodes/hooks/replay` and `POST /api/nodes/receipts` through its claim rows.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, Response};
use axum::routing::post;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};

use crate::execute::{self, Door};
use crate::node_hooks::{self, RECEIPTS_PATH, REPLAY_PATH};
use crate::thread_credential::{self, THREAD_CREDENTIAL_PATH};

const EXECUTE_PATH: &str = "/api/hooks/execute";

/// The hooks family's name: its `front_door.routes` key and its activation plan entry.
pub const HOOKS_FAMILY: &str = "hooks";

/// A node route: answered after the refusal gate and after authentication, so a refused or
/// missing credential is answered by admission before the handler runs.
const fn node_claim(path: &'static str) -> RouteClaim {
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact(path),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

/// The node routes live outside the family's `/api/hooks` prefix, so they are claim rows.
static CLAIMS: [RouteClaim; 2] = [node_claim(REPLAY_PATH), node_claim(RECEIPTS_PATH)];

/// The Hooks family, with access to the request's existing context. Its default backend
/// is Native.
pub struct HooksFamily<S> {
    context: fn(&S) -> &FamilyContext,
}

impl<S> HooksFamily<S> {
    /// Connects the family to the front door's shared context.
    pub const fn new(context: fn(&S) -> &FamilyContext) -> Self {
        Self { context }
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for HooksFamily<S> {
    fn name(&self) -> &'static str {
        HOOKS_FAMILY
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/hooks"]
    }

    /// Hook ingress, the node replay and receipt rows, and the gateway's rule pass serve
    /// natively unless `front_door.routes` names the family.
    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    /// Serves through the context's door, whose admission its inbox replays share, or else
    /// through one door per router.
    fn router(&self) -> Router<S> {
        let context = self.context;
        let door = Arc::new(Door::default());
        let missing = Arc::new(std::sync::Once::new());
        Router::new()
            .route(
                EXECUTE_PATH,
                post(move |State(state): State<S>, request: Request| {
                    let door = Arc::clone(&door);
                    let missing = Arc::clone(&missing);
                    async move {
                        let context = context(&state);
                        let door = context.extension::<Door>().unwrap_or_else(|| {
                            // The gateway's rule pass shares no admission with this fallback.
                            missing.call_once(|| {
                                tracing::error!(
                                    "hook door has no composed admission; serving with its own"
                                );
                            });
                            door
                        });
                        execute::serve(context, &door, request).await
                    }
                }),
            )
            .route(
                THREAD_CREDENTIAL_PATH,
                post(move |State(state): State<S>, request: Request| async move {
                    thread_credential::serve(context(&state), request).await
                }),
            )
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        &CLAIMS
    }

    /// Both rows answer every request they claim.
    fn serve_claim<'a>(
        &'a self,
        state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        let context = (self.context)(state);
        Box::pin(async move { Err(node_hooks::serve(context, request).await) })
    }
}
