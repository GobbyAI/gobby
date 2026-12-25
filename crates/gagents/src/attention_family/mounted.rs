//! The attention family as the daemon registers it. Dormant: its default backend is Proxy.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{Request, Response};
use axum::routing::get;
use gobby_core::admission::BrowserScope;
use gobby_core::family::FamilyContext;
use gobby_core::route_family::{BoxFut, RouteClaim, RouteFamily};
use gobby_terminals::ws::{TerminalHandle, TerminalLease};

use super::updates::{AttentionUpdates, UpdateRoute};
use super::{
    AttentionFamily, CLAIMS, FAMILY_NAME, ROSTER_CLAIM, ROSTER_PATH, RosterOnly, claimed,
};
use crate::attention::AttentionStore;
use crate::host::SharedAttentionHost;

/// Reads its store, terminal lease and host from the shared context on each request, because
/// serve binds them after the families are registered. A route that misses one it needs answers
/// `attention_unavailable`, after it has checked the caller.
pub struct MountedAttention<S> {
    context: fn(&S) -> &FamilyContext,
    updates: AttentionUpdates,
}

impl<S> MountedAttention<S> {
    /// Connects the family to the front door's shared context.
    pub const fn new(context: fn(&S) -> &FamilyContext) -> Self {
        Self {
            context,
            updates: AttentionUpdates::new(),
        }
    }
}

fn bound_lease(context: &FamilyContext) -> Option<Arc<TerminalLease>> {
    context.extension::<TerminalHandle>()?.current()
}

/// Without a terminal lease the roster would drop every seat it cannot look up.
async fn roster(context: &FamilyContext, parts: &Parts) -> Response<Body> {
    let lease = bound_lease(context);
    let store = context
        .extension::<AttentionStore>()
        .filter(|_| lease.is_some());
    AttentionFamily::roster_response(store.as_deref(), lease.as_deref(), parts).await
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for MountedAttention<S> {
    fn name(&self) -> &'static str {
        FAMILY_NAME
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/attention"]
    }

    fn router(&self) -> Router<S> {
        let context = self.context;
        Router::new().route(
            ROSTER_PATH,
            get(
                move |State(state): State<S>, request: Request<Body>| async move {
                    let (parts, _) = request.into_parts();
                    roster(context(&state), &parts).await
                },
            ),
        )
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        CLAIMS
    }

    fn claims(&self, parts: &Parts) -> bool {
        claimed(parts)
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&RosterOnly)
    }

    fn serve_claim<'a>(
        &'a self,
        state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            let context = (self.context)(state);
            let (parts, body) = request.into_parts();
            if ROSTER_CLAIM.matches(&parts.method, parts.uri.path(), false) {
                return Err(roster(context, &parts).await);
            }
            let Some((route, entry)) = UpdateRoute::matched(&parts) else {
                return Ok(Request::from_parts(parts, body));
            };
            let host = context.extension::<SharedAttentionHost>();
            let ready = match route {
                UpdateRoute::Respond => host.is_some() && bound_lease(context).is_some(),
                UpdateRoute::Metadata | UpdateRoute::Seen => true,
            };
            let store = context.extension::<AttentionStore>().filter(|_| ready);
            let host = host.as_deref().map(|host| &host.0);
            Err(self
                .updates
                .serve(store.as_ref(), host, route, entry, &parts, body)
                .await)
        })
    }
}
