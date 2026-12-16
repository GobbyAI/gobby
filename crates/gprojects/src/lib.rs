//! The Projects route family: `/api/projects`, `/api/files` and `/api/chat/attachments`.

pub mod admission_endpoint;
pub mod attachments;
pub mod checkout_files;
#[cfg(unix)]
mod checkout_git;
#[cfg(unix)]
mod checkout_paths;
mod checkout_write;
mod errors;
pub mod files_owner;
pub mod inventory;
pub mod migration;
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod migration_publish;
pub mod node_admission;
pub mod projects;
mod scope;
pub mod services;
pub mod user_document;
#[cfg(unix)]
pub mod verification;

use std::net::SocketAddr;
use std::sync::{LazyLock, OnceLock};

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

/// Every row the family claims.
static CLAIMS: LazyLock<Vec<RouteClaim>> = LazyLock::new(|| {
    [
        admission_endpoint::CLAIMS,
        user_document::CLAIMS,
        attachments::CLAIMS,
        projects::CLAIMS,
        checkout_files::CLAIMS,
        checkout_write::CLAIMS,
    ]
    .concat()
});

/// The Projects family and the service state its start hook builds.
///
/// It claims the node-admission row, which sits outside the family's prefixes, the
/// USER.md and attachment rows, project reads and mutations, and checkout file and Git rows.
/// Other requests under its prefixes are proxied unchanged whatever its backend. Its default backend
/// is Proxy, under which no row is consulted. Its browser scope governs only claimed
/// requests, so the scope changes no other traffic.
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
        &CLAIMS
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            let path = request.uri().path();
            if path.starts_with(attachments::PATH) {
                return attachments::serve(self.services(), request)
                    .await
                    .map_err(|response| *response);
            }
            if path == projects::FILES_PATH || path.starts_with(projects::PATH) {
                return projects::serve(self.services(), request)
                    .await
                    .map_err(|response| *response);
            }
            Err(match path {
                user_document::PATH => user_document::serve(self.services(), request).await,
                checkout_files::TREE_PATH
                | checkout_files::READ_PATH
                | checkout_files::IMAGE_PATH
                | checkout_files::STATUS_PATH
                | checkout_files::DIFF_PATH => {
                    checkout_files::serve(self.services(), request).await
                }
                checkout_write::PATH => checkout_write::serve(self.services(), request).await,
                _ => admission_endpoint::serve(self.services(), request).await,
            })
        })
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
