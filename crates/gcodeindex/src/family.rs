use axum::Json;
use axum::Router;
use axum::extract::{Path, RawQuery, Request, State};
use axum::http::{Method, StatusCode, request::Parts};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use gobby_core::admission::{self, CallerClass};
use gobby_core::family::FamilyContext;
use gobby_core::route_family::{
    Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use serde_json::json;

mod graph;
mod invalidate;
mod lifecycle;
mod path;
mod prune;
mod search;

const SEARCH_PATH: &str = "/api/code-index/graph/search";
const GRAPH_PATH: &str = "/api/code-index/graph";
const FILE_PATH: &str = "/api/code-index/graph/file";
const SYMBOL_PATH: &str = "/api/code-index/graph/symbol";
const BLAST_PATH: &str = "/api/code-index/graph/blast-radius";
const SYMBOL_PAIR_PATH: &str = "/api/code-index/graph/path";

const FILE_CLAIM: RouteClaim = graph_claim(PathMatch::Segment(FILE_PATH));
const SYMBOL_CLAIM: RouteClaim = graph_claim(PathMatch::Segment(SYMBOL_PATH));

const fn graph_claim(path: PathMatch) -> RouteClaim {
    RouteClaim {
        method: Some(Method::GET),
        path,
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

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
        Router::new()
            .route(
                SEARCH_PATH,
                get(
                    move |State(state): State<S>, RawQuery(query): RawQuery| async move {
                        search::serve(context(&state), query.as_deref()).await
                    },
                ),
            )
            .route(
                GRAPH_PATH,
                get(
                    move |State(state): State<S>, RawQuery(query): RawQuery| async move {
                        graph::serve(context(&state), query.as_deref(), graph::Input::Overview)
                            .await
                    },
                ),
            )
            .route(
                "/api/code-index/graph/file/{*path}",
                get(
                    move |State(state): State<S>,
                          RawQuery(query): RawQuery,
                          Path(path): Path<String>| async move {
                        graph::serve(context(&state), query.as_deref(), graph::Input::File(path))
                            .await
                    },
                ),
            )
            .route(
                "/api/code-index/graph/symbol/{id}/neighbors",
                get(
                    move |State(state): State<S>,
                          RawQuery(query): RawQuery,
                          Path(id): Path<String>| async move {
                        graph::serve(
                            context(&state),
                            query.as_deref(),
                            graph::Input::Neighbors(id),
                        )
                        .await
                    },
                ),
            )
            .route(
                BLAST_PATH,
                get(
                    move |State(state): State<S>, RawQuery(query): RawQuery| async move {
                        graph::serve(context(&state), query.as_deref(), graph::Input::BlastRadius)
                            .await
                    },
                ),
            )
            .route(
                SYMBOL_PAIR_PATH,
                get(
                    move |State(state): State<S>, RawQuery(query): RawQuery| async move {
                        path::serve(context(&state), query.as_deref()).await
                    },
                ),
            )
            .route(
                "/api/code-index/graph/clear",
                post(
                    move |State(state): State<S>, RawQuery(query): RawQuery| async move {
                        lifecycle::serve(
                            context(&state),
                            query.as_deref(),
                            lifecycle::Action::Clear,
                        )
                        .await
                    },
                ),
            )
            .route(
                "/api/code-index/graph/rebuild",
                post(
                    move |State(state): State<S>, RawQuery(query): RawQuery| async move {
                        lifecycle::serve(
                            context(&state),
                            query.as_deref(),
                            lifecycle::Action::Rebuild,
                        )
                        .await
                    },
                ),
            )
            .route(
                "/api/code-index/invalidate",
                post(move |State(state): State<S>, request: Request| async move {
                    invalidate::serve(context(&state), request).await
                }),
            )
            .route(
                "/api/code-index/prune",
                post(move |State(state): State<S>, request: Request| async move {
                    prune::serve(context(&state), request).await
                }),
            )
    }

    fn claims(&self, parts: &Parts) -> bool {
        let path = parts.uri.path();
        parts.method == Method::GET
            && admission::of(parts).class() == Some(CallerClass::ApiKey)
            && (matches!(
                path,
                SEARCH_PATH | GRAPH_PATH | BLAST_PATH | SYMBOL_PAIR_PATH
            ) || (FILE_CLAIM.matches(&parts.method, path, false)
                && path
                    .strip_prefix("/api/code-index/graph/file/")
                    .is_some_and(|rest| !rest.is_empty()))
                || (SYMBOL_CLAIM.matches(&parts.method, path, false)
                    && path
                        .strip_prefix("/api/code-index/graph/symbol/")
                        .and_then(|rest| rest.strip_suffix("/neighbors"))
                        .is_some_and(|id| !id.is_empty() && !id.contains('/'))))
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
