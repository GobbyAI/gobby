//! The communications route family: dormant (Proxy) by compiled default.

use std::sync::{Arc, OnceLock};

use axum::Router;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};

use crate::http;

/// The communications transport boundary. The hub owns the tables; Python writes them.
#[derive(Clone, Default)]
pub struct CommsFamily {
    pool: Option<Arc<Pool>>,
    context: Option<&'static OnceLock<CommsFamily>>,
}

/// The native owner's routes for channels, sends, attachments and webhooks.
#[derive(Clone)]
pub struct CommsRoutes(pub Router);

static SERVICES: OnceLock<CommsFamily> = OnceLock::new();

/// The registered family. `start` binds the serve pool once.
pub static COMMS: CommsFamily = CommsFamily {
    pool: None,
    context: Some(&SERVICES),
};

impl CommsFamily {
    /// A family over `pool`, for a test door.
    pub fn with_pool(pool: Arc<Pool>) -> Self {
        Self {
            pool: Some(pool),
            context: None,
        }
    }

    /// A family that serves `routes`, for a test door.
    pub fn with_routes(_routes: CommsRoutes) -> Self {
        Self::default()
    }

    pub fn pool(&self) -> Option<&Pool> {
        self.current().pool.as_deref()
    }

    fn current(&self) -> &Self {
        self.context.and_then(OnceLock::get).unwrap_or(self)
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for CommsFamily {
    fn name(&self) -> &'static str {
        "communications"
    }

    /// Webhooks and attachments stay with Python (COMMS-2), so the family names the three
    /// prefixes it ports rather than `/api/comms`.
    fn prefixes(&self) -> &'static [&'static str] {
        &[
            "/api/comms/channels",
            "/api/comms/messages",
            "/api/comms/send",
        ]
    }

    fn router(&self) -> Router<S> {
        http::router(self.clone())
    }

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            if let Some(services) = self.context {
                services.get_or_init(|| Self {
                    pool: ctx.serve_pool(),
                    context: None,
                });
            }
            Ok(())
        })
    }
}
