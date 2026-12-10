//! The Hooks route family: `POST /api/hooks/execute`.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::routing::post;
use gobby_core::family::FamilyContext;
use gobby_core::route_family::RouteFamily;

use crate::execute::{self, Door};

const EXECUTE_PATH: &str = "/api/hooks/execute";

/// The Hooks family, with access to the request's existing context. Its default backend
/// is Proxy until the checkpoint's activation commit.
pub struct HooksFamily<S> {
    context: fn(&S) -> &FamilyContext,
}

impl<S> HooksFamily<S> {
    /// Connects the family to the front door's shared context.
    pub const fn new(context: fn(&S) -> &FamilyContext) -> Self {
        Self { context }
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for HooksFamily<S> {
    fn name(&self) -> &'static str {
        "hooks"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/hooks"]
    }

    /// One admission table per router, so each front door admits its own sessions.
    fn router(&self) -> Router<S> {
        let context = self.context;
        let door = Arc::new(Door::default());
        Router::new().route(
            EXECUTE_PATH,
            post(move |State(state): State<S>, request: Request| {
                let door = Arc::clone(&door);
                async move { execute::serve(context(&state), &door, request).await }
            }),
        )
    }
}
