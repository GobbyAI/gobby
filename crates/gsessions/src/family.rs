use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::http::request::Parts;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};

/// The shared serve pool. Future session operations acquire transactions from it.
pub struct SessionServices {
    pool: Arc<Pool>,
}

impl SessionServices {
    pub fn from_context(ctx: &FamilyContext) -> Option<Self> {
        ctx.serve_pool().map(|pool| Self { pool })
    }

    pub fn pool(&self) -> &Pool {
        &self.pool
    }
}

/// Process-local binding, initialized by the family startup hook.
#[derive(Default)]
pub struct SessionsFamily {
    services: OnceLock<SessionServices>,
}

pub static SESSIONS: SessionsFamily = SessionsFamily {
    services: OnceLock::new(),
};

impl SessionsFamily {
    pub fn services(&self) -> Option<&SessionServices> {
        self.services.get()
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for SessionsFamily {
    fn name(&self) -> &'static str {
        "sessions"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/sessions"]
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn claims(&self, _parts: &Parts) -> bool {
        false
    }

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            if let Some(services) = SessionServices::from_context(ctx) {
                self.services.get_or_init(|| services);
            }
            Ok(())
        })
    }
}
