//! Source-control route family for the Gobby daemon.
//!
//! The Proxy default stays in force until the family cut. A started native family uses
//! the shared admission checks and resolves Git roots exclusively from registered checkouts.

mod http {
    pub(crate) mod admission;
    pub(crate) mod branch_checkout;
    pub(crate) mod branches;
    pub(crate) mod commits;
    pub(crate) mod diff;
    pub(crate) mod operator_merge;
    pub(crate) mod resolve;
    pub(crate) mod service;
    pub(crate) mod status;
    pub(crate) mod status_route;
}

pub mod merge;
pub use http::branches::list_branches;
pub use http::commits::list_branch_commits;
pub use http::diff::get_diff;
pub use http::status::{
    BRANCH_STATUS_ARGS, BRANCH_STATUS_TIMEOUT, BranchStatus, get_local_status, parse_branch_status,
};
pub use http::status_route::{
    RemoteGitStatus, StatusDispatcher, StatusPort, StatusScope, StatusTarget, WorkspaceCounts,
};
#[cfg(unix)]
pub use merge::checkout_guard;

use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Request, Response};
use gobby_core::admission::{BrowserScope, Refusal};
use gobby_core::family::{FamilyContext, lifecycle::HookError};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteClaim, RouteFamily};

pub use http::service::NodeStatus;

/// The source-control family.
#[derive(Default)]
pub struct SourceControlFamily {
    /// Read to resolve a confined caller's project. Without them that resolution fails closed.
    checkouts: OnceLock<http::resolve::Checkouts>,
    status: OnceLock<StatusDispatcher>,
}

/// The family's registry entry.
pub static SOURCE_CONTROL: SourceControlFamily = SourceControlFamily {
    checkouts: OnceLock::new(),
    status: OnceLock::new(),
};

impl SourceControlFamily {
    /// Bind only the checkout resolver for admission replay without a native service.
    pub fn with_checkouts(pool: Arc<Pool>, machine_id: impl Into<String>) -> Self {
        Self {
            checkouts: OnceLock::from(http::resolve::Checkouts::new(pool, machine_id.into())),
            status: OnceLock::new(),
        }
    }
}

impl<S: Clone + Send + Sync + NodeStatus + 'static> RouteFamily<S> for SourceControlFamily {
    fn name(&self) -> &'static str {
        "source_control"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&http::admission::SourceControlScope)
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        http::admission::CLAIMS
    }

    fn claim_enabled(&self, _state: &S) -> bool {
        self.status.get().is_some()
    }

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            if let Some(pool) = ctx.serve_pool() {
                let home = ctx.home().to_owned();
                let machine = tokio::task::spawn_blocking(move || {
                    gobby_core::machine::read_machine_id_from_home(&home)
                })
                .await;
                if let Ok(Ok(machine)) = machine
                    && uuid::Uuid::parse_str(&machine).is_ok()
                {
                    self.checkouts.get_or_init(|| {
                        let checkouts = http::resolve::Checkouts::new(pool, machine);
                        #[cfg(unix)]
                        let checkouts = checkouts.with_merge_resolver(
                            ctx.extension::<merge::MergeResolverSlot>()
                                .map(|slot| Arc::clone(slot.as_ref())),
                        );
                        checkouts
                    });
                    self.status.get_or_init(StatusDispatcher::default);
                }
            }
            Ok(())
        })
    }

    fn serve_claim<'a>(
        &'a self,
        state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            let (mut parts, body) = request.into_parts();
            if let Some(refusal) = http::admission::refusal(&parts) {
                return Err(refusal);
            }
            let checkouts = self.checkouts.get();
            http::resolve::confined_project(checkouts, &mut parts)
                .await
                .map_err(Refusal::into_response)?;
            let (Some(checkouts), Some(status)) = (checkouts, self.status.get()) else {
                return Ok(Request::from_parts(parts, body));
            };
            if !http::admission::is_row(&parts.method, parts.uri.path()) {
                return Ok(Request::from_parts(parts, body));
            }
            Err(http::service::serve(checkouts, status, state, parts, body).await)
        })
    }
}
