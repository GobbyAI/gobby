//! The Projects route family: `/api/projects`, `/api/files` and `/api/chat/attachments`.

pub mod inventory;
pub mod services;

use std::sync::OnceLock;

use axum::Router;
use gobby_core::route_family::RouteFamily;

pub use services::ProjectServices;

/// The Projects family and the service state its start hook builds.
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
        &[]
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }
}
