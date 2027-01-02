//! The communications route family: dormant (Proxy) by compiled default.

use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::routing::any;
use gobby_core::admission::{BrowserScope, ObjectScope};
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};

use crate::http;

/// The communications transport boundary. The hub owns the tables; Python writes them.
#[derive(Clone, Default)]
pub struct CommsFamily {
    pool: Option<Arc<Pool>>,
    routes: Option<CommsRoutes>,
    context: Option<&'static OnceLock<CommsFamily>>,
}

/// The native owner's routes for channels, sends, attachments and webhooks. Until `start` finds
/// them in its context, Python answers those requests whatever the family's backend is.
#[derive(Clone)]
pub struct CommsRoutes(pub Router);

static SERVICES: OnceLock<CommsFamily> = OnceLock::new();

/// The registered family. `start` binds the serve pool and the native owner's routes once.
pub static COMMS: CommsFamily = CommsFamily {
    pool: None,
    routes: None,
    context: Some(&SERVICES),
};

const WEBHOOKS: &str = "/api/comms/webhooks";

/// Whether `path` is `prefix` or lies below it.
fn under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// A caller a class B cookie confines may read a webhook's challenge echo and nothing else.
struct WebhookReads;

impl BrowserScope for WebhookReads {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        let read = matches!(*method, Method::GET | Method::HEAD);
        (read && path != WEBHOOKS && under(path, WEBHOOKS)).then_some(ObjectScope::ProjectSelector)
    }
}

impl CommsFamily {
    /// A family over `pool`, for a test door.
    pub fn with_pool(pool: Arc<Pool>) -> Self {
        Self {
            pool: Some(pool),
            ..Self::default()
        }
    }

    /// A family that serves `routes`, for a test door.
    pub fn with_routes(routes: CommsRoutes) -> Self {
        Self {
            routes: Some(routes),
            ..Self::default()
        }
    }

    pub fn pool(&self) -> Option<&Pool> {
        self.current().pool.as_deref()
    }

    fn routes(&self) -> Option<&CommsRoutes> {
        self.current().routes.as_ref()
    }

    fn current(&self) -> &Self {
        self.context.and_then(OnceLock::get).unwrap_or(self)
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for CommsFamily {
    fn name(&self) -> &'static str {
        "communications"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[
            "/api/comms/attachment",
            "/api/comms/channels",
            "/api/comms/messages",
            "/api/comms/send",
            WEBHOOKS,
        ]
    }

    /// With the owner's routes bound, a path none of them names is answered here too. A request
    /// no route takes would otherwise reach the proxy. The families start before the front door
    /// builds its table from this.
    fn router(&self) -> Router<S> {
        let router = http::router(self.clone());
        match self.routes() {
            Some(CommsRoutes(routes)) => router.merge(routes.clone().with_state(())).route(
                "/api/comms/{*rest}",
                any(|| async { StatusCode::NOT_FOUND }),
            ),
            None => router,
        }
    }

    /// Without the owner's routes an attachment or webhook request reaches Python unread. The
    /// other prefixes are claimed as before: a refused caller is answered here.
    fn claims(&self, parts: &Parts) -> bool {
        let path = parts.uri.path();
        self.routes().is_some() || !(under(path, "/api/comms/attachment") || under(path, WEBHOOKS))
    }

    fn preflight_owned(&self, _method: &Method, _path: &str) -> bool {
        self.routes().is_some()
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&WebhookReads)
    }

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            if let Some(services) = self.context {
                services.get_or_init(|| Self {
                    pool: ctx.serve_pool(),
                    routes: ctx.extension::<CommsRoutes>().as_deref().cloned(),
                    context: None,
                });
            }
            Ok(())
        })
    }
}
