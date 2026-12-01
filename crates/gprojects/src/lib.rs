//! The Projects route family: `/api/projects`, `/api/files` and `/api/chat/attachments`.

pub mod admission_endpoint;
pub mod inventory;
pub mod node_admission;
mod scope;
pub mod services;

use std::net::SocketAddr;
use std::sync::OnceLock;

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Request, Response};
use gobby_core::admission::BrowserScope;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::route_family::{BoxFut, RouteClaim, RouteFamily};

pub use services::ProjectServices;

/// The paths the family owns. `/api/chat/attachments` is narrower than `/api/chat`, so a
/// later chat family keeps the rest of `/api/chat`.
const PREFIXES: &[&str] = &["/api/projects", "/api/files", "/api/chat/attachments"];

/// The Projects family and the service state its start hook builds.
///
/// It claims one route: the node-admission row, which the hub answers natively and which
/// sits outside the family's prefixes. Every other request under its prefixes is proxied
/// unchanged whatever its backend, and its default backend is Proxy. Its browser scope
/// governs only claimed requests, so the scope changes no other traffic.
pub struct ProjectsFamily {
    services: OnceLock<ProjectServices>,
}

/// The one Projects family the daemon registers.
pub static PROJECTS: ProjectsFamily = ProjectsFamily::new();

impl Default for ProjectsFamily {
    fn default() -> Self {
        Self::new()
    }
}

impl ProjectsFamily {
    /// A family whose service state no start hook has built yet. The daemon registers one
    /// static; a test may build a fresh family for each door it starts.
    pub const fn new() -> Self {
        Self {
            services: OnceLock::new(),
        }
    }

    /// The service state, once the start hook has built it.
    pub fn services(&self) -> Option<&ProjectServices> {
        self.services.get()
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for ProjectsFamily {
    fn name(&self) -> &'static str {
        "projects"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        PREFIXES
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&scope::ProjectsScope)
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        admission_endpoint::CLAIMS
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move { Err(admission_endpoint::serve(self.services(), request).await) })
    }

    /// Builds the service state from the context. The hook runs only for a Native or
    /// Compare entry; a later start keeps the first state.
    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            self.services
                .get_or_init(|| ProjectServices::from_context(ctx));
            Ok(())
        })
    }
}
