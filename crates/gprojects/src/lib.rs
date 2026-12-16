//! The Projects route family: `/api/projects`, `/api/files` and `/api/chat/attachments`.

pub mod admission_endpoint;
pub mod attachments;
pub mod checkout_files;
#[cfg(unix)]
mod checkout_git;
#[cfg(unix)]
mod checkout_paths;
mod checkout_write;
mod compare;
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
use std::sync::{Arc, LazyLock, OnceLock};

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Request, Response, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use gobby_core::admission::BrowserScope;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::route_family::{BoxFut, RouteClaim, RouteFamily};

pub use services::ProjectServices;

/// Namespace states used by the isolated activation rehearsal.
#[derive(Clone, Copy)]
pub enum ProjectsNamespace {
    /// Both names are available over the pre-relocation layout for prepared verification.
    Prepared,
    /// The first wave serves the existing routes only.
    Legacy,
    /// The hub namespace owns attachments and USER.md still has its old alias.
    Hub,
    /// The old USER.md alias has been retired as well.
    HubOnly,
}

#[derive(PartialEq, Eq)]
enum RouteDisposition {
    Serve,
    PassThrough,
    Retired,
}

impl ProjectsNamespace {
    fn disposition(self, row: &inventory::RouteRow) -> RouteDisposition {
        let path = row.path;
        match self {
            Self::Legacy if path.starts_with("/api/hub/") => RouteDisposition::PassThrough,
            Self::Hub | Self::HubOnly if path.starts_with(attachments::PATH) => {
                RouteDisposition::Retired
            }
            Self::HubOnly if path == user_document::PATH => RouteDisposition::Retired,
            _ => RouteDisposition::Serve,
        }
    }

    fn attachment_layout(self) -> attachments::namespace::AttachmentNamespace {
        use attachments::namespace::AttachmentNamespace;
        match self {
            Self::Prepared | Self::Legacy => AttachmentNamespace::Legacy,
            Self::Hub | Self::HubOnly => AttachmentNamespace::Canonical,
        }
    }
}

/// The paths the family owns. `/api/chat/attachments` is narrower than `/api/chat`, so a
/// later chat family keeps the rest of `/api/chat`.
const PREFIXES: &[&str] = &[
    "/api/projects",
    "/api/files",
    attachments::PATH,
    attachments::HUB_PATH,
    user_document::HUB_PATH,
];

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
    services: LazyLock<Arc<OnceLock<ProjectServices>>>,
    namespace: ProjectsNamespace,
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
        Self::with_namespace(ProjectsNamespace::Prepared)
    }

    /// Selects an explicit namespace state for the isolated activation rehearsal.
    pub const fn with_namespace(namespace: ProjectsNamespace) -> Self {
        Self {
            services: LazyLock::new(|| Arc::new(OnceLock::new())),
            namespace,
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
        let mut router = Router::new();
        for row in inventory::ROUTES.iter().filter(|row| row.method == "GET") {
            if streaming_content(row) {
                continue;
            }
            let services = Arc::clone(&self.services);
            let namespace = self.namespace;
            router = router.route(
                row.path,
                get(move |request: Request<Body>| async move {
                    match serve(namespace, services.get(), request).await {
                        Ok(_) => StatusCode::NOT_FOUND.into_response(),
                        Err(response) => *response,
                    }
                }),
            );
        }
        router
    }

    fn claims(&self, parts: &Parts) -> bool {
        scope::route(&parts.method, parts.uri.path()).is_some_and(|row| {
            !streaming_content(row)
                && self.namespace.disposition(row) != RouteDisposition::PassThrough
        })
    }

    fn check_proxied<'a>(
        &'a self,
        parts: &'a Parts,
        request: &'a [u8],
        status: StatusCode,
        response: &'a [u8],
    ) -> BoxFut<'a, gobby_core::route_family::ProxiedCheck> {
        Box::pin(compare::check_proxied(
            self.services(),
            parts,
            request,
            status,
            response,
        ))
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
            serve(self.namespace, self.services(), request)
                .await
                .map_err(|response| *response)
        })
    }

    /// Builds the service state from the context. The hook runs only for a Native or
    /// Compare entry; a later start keeps the first state.
    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            self.services.get_or_init(|| {
                ProjectServices::from_context_with_attachment_layout(
                    ctx,
                    self.namespace.attachment_layout(),
                )
            });
            Ok(())
        })
    }
}

fn streaming_content(row: &inventory::RouteRow) -> bool {
    row.method == "GET"
        && attachments::attachment_suffix(row.path).is_some()
        && row.path.ends_with("/content")
}

async fn serve(
    namespace: ProjectsNamespace,
    services: Option<&ProjectServices>,
    request: Request<Body>,
) -> Result<Request<Body>, Box<Response<Body>>> {
    let path = request.uri().path();
    if let Some(row) = scope::route(request.method(), path) {
        match namespace.disposition(row) {
            RouteDisposition::Serve => {}
            RouteDisposition::PassThrough => return Ok(request),
            RouteDisposition::Retired => {
                return Err(Box::new(user_document::reply(
                    StatusCode::NOT_FOUND,
                    &serde_json::json!({"detail": "Not Found"}),
                )));
            }
        }
    }
    if attachments::attachment_suffix(path).is_some() {
        return attachments::serve(services, request).await;
    }
    if path == projects::FILES_PATH || path.starts_with(projects::PATH) {
        return projects::serve(services, request).await;
    }
    Err(Box::new(match path {
        user_document::PATH | user_document::HUB_PATH => {
            user_document::serve(services, request).await
        }
        checkout_files::TREE_PATH
        | checkout_files::READ_PATH
        | checkout_files::IMAGE_PATH
        | checkout_files::STATUS_PATH
        | checkout_files::DIFF_PATH => checkout_files::serve(services, request).await,
        checkout_write::PATH => checkout_write::serve(services, request).await,
        _ => admission_endpoint::serve(services, request).await,
    }))
}
