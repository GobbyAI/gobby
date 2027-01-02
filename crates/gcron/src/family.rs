use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use gobby_core::admission::{BrowserScope, Caller};
use gobby_core::domain_error::DomainError;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, ProxiedCheck, RouteFamily};
use uuid::Uuid;

use crate::admission::ManualAdmission;
use crate::browser::CronScope;
use crate::http::{self, Route};
use crate::output_files::OutputFiles;
use crate::protection::ProtectedService;

pub use crate::http::ProjectContext;

pub type ManualRunner =
    dyn Fn(Uuid, Uuid) -> BoxFut<'static, Result<ManualAdmission, DomainError>> + Send + Sync;

/// The dormant Cron transport boundary. Cron storage stays owned by the hub.
#[derive(Clone, Default)]
pub struct CronFamily {
    pool: Option<Arc<Pool>>,
    manual: Option<Arc<ManualRunner>>,
    protected: Option<ProtectedService>,
    files: Option<OutputFiles>,
    operator: Option<Arc<OperatorProof>>,
    context: Option<&'static OnceLock<CronFamily>>,
}

static SERVICES: OnceLock<CronFamily> = OnceLock::new();
pub static CRON: CronFamily = CronFamily {
    pool: None,
    manual: None,
    protected: None,
    files: None,
    operator: None,
    context: Some(&SERVICES),
};

/// Routes and service consumers receive the same lease-owner manual entry point.
pub struct ManualService(pub Arc<ManualRunner>);

pub type OperatorProof = dyn for<'a> Fn(&'a Parts) -> BoxFut<'a, bool> + Send + Sync;

/// Verifies the daemon's local machine credential for CLI-only routes.
pub struct OperatorService(pub Arc<OperatorProof>);

impl CronFamily {
    pub fn with_pool(pool: Arc<Pool>) -> Self {
        Self {
            pool: Some(pool),
            ..Self::default()
        }
    }

    pub fn with_manual(mut self, manual: Arc<ManualRunner>) -> Self {
        self.manual = Some(manual);
        self
    }

    #[must_use]
    pub fn with_protected(mut self, protected: ProtectedService) -> Self {
        self.protected = Some(protected);
        self
    }

    pub(crate) fn protected(&self) -> Option<&ProtectedService> {
        self.current().protected.as_ref()
    }

    pub fn manual(&self) -> Option<&ManualRunner> {
        self.current().manual.as_deref()
    }

    pub fn pool(&self) -> Option<&Pool> {
        self.current().pool.as_deref()
    }

    pub(crate) fn files(&self) -> Option<&OutputFiles> {
        self.current().files.as_ref()
    }

    pub(crate) async fn operator_admitted(&self, caller: &Caller, parts: &Parts) -> bool {
        match caller {
            Caller::BreakGlass => true,
            Caller::ApiKey { .. } => match &self.current().operator {
                Some(prove) => prove(parts).await,
                None => false,
            },
            _ => false,
        }
    }

    fn current(&self) -> &Self {
        self.context.and_then(OnceLock::get).unwrap_or(self)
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
        http::router(self.clone())
    }

    fn claims(&self, parts: &Parts) -> bool {
        (parts.method == Method::GET
            && parts.uri.path() == http::PROTECTED_RUNS
            && self.protected().is_some())
            || Route::of(parts).is_some()
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&CronScope)
    }

    fn preflight_owned(&self, method: &Method, path: &str) -> bool {
        Route::matches(method, path).is_some()
    }

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            if let Some(services) = self.context {
                services.get_or_init(|| Self {
                    pool: ctx.serve_pool(),
                    manual: ctx
                        .extension::<ManualService>()
                        .map(|service| Arc::clone(&service.0)),
                    protected: ctx.extension::<ProtectedService>().as_deref().cloned(),
                    files: ctx.extension::<OutputFiles>().as_deref().cloned(),
                    operator: ctx
                        .extension::<OperatorService>()
                        .map(|service| Arc::clone(&service.0)),
                    context: None,
                });
            }
            Ok(())
        })
    }

    fn check_proxied<'a>(
        &'a self,
        parts: &'a Parts,
        request: &'a [u8],
        status: StatusCode,
        response: &'a [u8],
    ) -> BoxFut<'a, ProxiedCheck> {
        Box::pin(crate::compare::check(
            self, parts, request, status, response,
        ))
    }
}
