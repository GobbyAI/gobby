use std::sync::Arc;

use axum::Router;
use axum::http::request::Parts;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};
use uuid::Uuid;

use crate::admission::ManualAdmission;

pub type ManualRunner =
    dyn Fn(Uuid, Uuid) -> BoxFut<'static, Result<ManualAdmission, DomainError>> + Send + Sync;

/// The dormant Cron transport boundary. Cron storage stays owned by the hub.
#[derive(Default)]
pub struct CronFamily {
    pool: Option<Arc<Pool>>,
    manual: Option<Arc<ManualRunner>>,
}

impl CronFamily {
    pub fn with_pool(pool: Arc<Pool>) -> Self {
        Self {
            pool: Some(pool),
            manual: None,
        }
    }

    pub fn with_manual(mut self, manual: Arc<ManualRunner>) -> Self {
        self.manual = Some(manual);
        self
    }

    pub fn manual(&self) -> Option<&ManualRunner> {
        self.manual.as_deref()
    }

    pub fn pool(&self) -> Option<&Pool> {
        self.pool.as_deref()
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for CronFamily {
    fn name(&self) -> &'static str {
        "cron"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/cron", "/api/admin/cron/protected-runs"]
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }
}
