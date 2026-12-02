use axum::Json;
use axum::Router;
use axum::extract::{RawQuery, State};
use axum::http::{Method, StatusCode, request::Parts};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use gobby_core::admission::{self, CallerClass};
use gobby_core::family::FamilyContext;
use gobby_core::route_family::RouteFamily;
use serde_json::json;

mod search;

const SEARCH_PATH: &str = "/api/code-index/graph/search";

/// The selectable code index family, with access to the request's existing context.
pub struct CodeIndexFamily<S> {
    context: fn(&S) -> &FamilyContext,
}

impl<S> CodeIndexFamily<S> {
    /// Connects the family to the front door's shared context.
    pub const fn new(context: fn(&S) -> &FamilyContext) -> Self {
        Self { context }
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for CodeIndexFamily<S> {
    fn name(&self) -> &'static str {
        "code_index"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/code-index"]
    }

    fn router(&self) -> Router<S> {
        let context = self.context;
        Router::new().route(
            SEARCH_PATH,
            get(
                move |State(state): State<S>, RawQuery(query): RawQuery| async move {
                    search::serve(context(&state), query.as_deref()).await
                },
            ),
        )
    }

    fn claims(&self, parts: &Parts) -> bool {
        parts.method == Method::GET
            && parts.uri.path() == SEARCH_PATH
            && admission::of(parts).class() == Some(CallerClass::ApiKey)
    }
}

fn detail(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"detail": message}))).into_response()
}

fn graph_failure(operation: &str) -> Response {
    log::error!("code_index: {operation} failed");
    detail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Code graph request failed",
    )
}
