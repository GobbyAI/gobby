//! Registration of the Skills surface in the shared front door.

use axum::Router;
use axum::http::request::Parts;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;

pub struct SkillsFamily;

pub static SKILLS: SkillsFamily = SkillsFamily;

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
        Router::new()
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }
}
