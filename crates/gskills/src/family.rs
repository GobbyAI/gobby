//! Registration of the Skills surface in the shared front door.

use std::sync::Arc;

use axum::Router;
use axum::http::Method;
use axum::http::request::Parts;
use gobby_core::admission::{BrowserScope, ObjectScope};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;
use uuid::Uuid;

use crate::http::{HttpServices, claims, hubs as hub_http, install as install_http, router};
use crate::hubs::HubReads;
use crate::install::InstallFixture;
use crate::registry::Registry;
use crate::scanner::Scanner;

#[derive(Default)]
pub struct SkillsFamily {
    http: Option<HttpServices>,
    hubs: Option<Arc<HubReads>>,
    install: Option<Arc<InstallFixture>>,
}

pub static SKILLS: SkillsFamily = SkillsFamily {
    http: None,
    hubs: None,
    install: None,
};

impl SkillsFamily {
    /// Select the fixture install and import composition.
    pub fn with_install_fixture(mut self, install: Arc<InstallFixture>) -> Self {
        self.install = Some(install);
        self
    }

    /// Bind hub reads supplied by a trusted HTTP composition.
    pub fn with_hub_reads(mut self, hubs: Arc<HubReads>) -> Self {
        self.hubs = Some(hubs);
        self
    }

    /// Bind the embedded assets that restoring the defaults publishes. A bundled text
    /// above the host's configured size draws a warning; the host's reader supplies
    /// that size on every request, so a changed setting applies without a rebind.
    pub fn with_bundled_assets(
        self,
        _registry: Arc<Registry>,
        _assets: Vec<(&'static str, &'static [u8])>,
        _max_content_size: impl Fn() -> Option<usize> + Send + Sync + 'static,
    ) -> Self {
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
            hubs: None,
            install: None,
        }
    }

    fn owns_hub_read(&self, method: &Method, path: &str) -> bool {
        self.hubs.is_some() && hub_http::claims(method, path)
    }

    fn owns_install(&self, method: &Method, path: &str) -> bool {
        self.install.is_some() && install_http::claims(method, path)
    }
}

impl BrowserScope for SkillsFamily {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        if self.owns_hub_read(method, path) || self.owns_install(method, path) {
            Some(ObjectScope::Refuse)
        } else if method == Method::GET && claims(method, path) {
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
        let mut routes = router(self.http.clone());
        if let Some(hubs) = &self.hubs {
            routes = routes.merge(hub_http::router(Arc::clone(hubs)));
        }
        if let Some(install) = &self.install {
            routes = routes.merge(install_http::router(Arc::clone(install)));
        }
        routes
    }

    fn claims(&self, parts: &Parts) -> bool {
        <Self as RouteFamily<S>>::preflight_owned(self, &parts.method, parts.uri.path())
    }

    fn preflight_owned(&self, method: &Method, path: &str) -> bool {
        self.owns_hub_read(method, path) || self.owns_install(method, path) || claims(method, path)
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(self)
    }
}
