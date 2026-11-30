//! The Projects route family: `/api/projects`, `/api/files` and `/api/chat/attachments`.

pub mod inventory;
pub mod node_admission;
mod scope;
pub mod services;

use std::sync::OnceLock;

use axum::Router;
use axum::http::request::Parts;
use gobby_core::admission::BrowserScope;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::route_family::{BoxFut, RouteFamily};

pub use services::ProjectServices;

/// The paths the family owns. `/api/chat/attachments` is narrower than `/api/chat`, so a
/// later chat family keeps the rest of `/api/chat`.
const PREFIXES: &[&str] = &["/api/projects", "/api/files", "/api/chat/attachments"];

/// The Projects family and the service state its start hook builds.
///
/// It implements no route yet: it claims nothing, so every request under its prefixes is
/// proxied unchanged whatever its backend, and its default backend is Proxy. Its browser
/// scope is declared, but nothing is claimed, so the scope changes no traffic until a
/// handler claims a route: dispatch answers a scope refusal only for a claimed request.
pub struct ProjectsFamily {
    services: OnceLock<ProjectServices>,
}

/// The one Projects family the daemon registers.
pub static PROJECTS: ProjectsFamily = ProjectsFamily {
    services: OnceLock::new(),
};

impl ProjectsFamily {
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
