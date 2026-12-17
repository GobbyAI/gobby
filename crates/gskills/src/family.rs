//! Registration of the Skills surface in the shared front door.

use std::sync::Arc;

use axum::Router;
use axum::http::Method;
use axum::http::request::Parts;
use gobby_core::admission::{BrowserScope, ObjectScope};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;
use uuid::Uuid;

use crate::http::{HttpServices, claims, router};
use crate::hubs::HubReads;
use crate::registry::Registry;
use crate::scanner::Scanner;

#[derive(Default)]
pub struct SkillsFamily {
    http: Option<HttpServices>,
}

pub static SKILLS: SkillsFamily = SkillsFamily { http: None };

impl SkillsFamily {
    /// Bind hub reads supplied by a trusted HTTP composition.
    pub fn with_hub_reads(self, _hubs: Arc<HubReads>) -> Self {
        self
    }

    /// Bind the services supplied by a trusted HTTP composition.
    pub fn with_http_services(
        registry: Arc<Registry>,
        scanner: Arc<Scanner>,
        default_project: Option<Uuid>,
    ) -> Self {
        Self {
            http: Some(HttpServices {
                registry,
                scanner,
                default_project,
            }),
        }
    }
}

impl BrowserScope for SkillsFamily {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        if method == Method::GET && claims(method, path) {
            Some(ObjectScope::ProjectSelector)
        } else {
            None
        }
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for SkillsFamily {
    fn name(&self) -> &'static str {
        "skills"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/skills"]
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Proxy
    }

    fn router(&self) -> Router<S> {
        router(self.http.clone())
    }

    fn claims(&self, parts: &Parts) -> bool {
        claims(&parts.method, parts.uri.path())
    }

    fn preflight_owned(&self, method: &Method, path: &str) -> bool {
        claims(method, path)
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(self)
    }
}
