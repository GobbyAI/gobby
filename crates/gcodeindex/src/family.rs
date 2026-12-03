use axum::Json;
use axum::Router;
use axum::extract::{Path, RawQuery, Request, State};
use axum::http::{Method, StatusCode, request::Parts};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use gobby_core::admission::{self, Admission, BrowserScope, CallerClass, ObjectScope};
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
const PRUNE_PATH: &str = "/api/code-index/prune";

/// The caller classes served the reads the web UI makes.
const READ_CALLERS: &[CallerClass] = &[
    CallerClass::ApiKey,
    CallerClass::BreakGlass,
    CallerClass::Browser,
    CallerClass::BrowserConfined,
];
/// The caller classes served a global prune, which reaches every project.
const PRUNE_CALLERS: &[CallerClass] = &[
    CallerClass::ApiKey,
    CallerClass::BreakGlass,
    CallerClass::Browser,
];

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

/// True for the reads the web UI makes. The symbol path read is not one of them.
fn is_ui_read(method: &Method, path: &str) -> bool {
    method == Method::GET
        && (matches!(path, SEARCH_PATH | GRAPH_PATH | BLAST_PATH)
            || (FILE_CLAIM.matches(method, path, false)
                && path
                    .strip_prefix("/api/code-index/graph/file/")
                    .is_some_and(|rest| !rest.is_empty()))
            || (SYMBOL_CLAIM.matches(method, path, false)
                && path
                    .strip_prefix("/api/code-index/graph/symbol/")
                    .and_then(|rest| rest.strip_suffix("/neighbors"))
                    .is_some_and(|id| !id.is_empty() && !id.contains('/'))))
}

/// Serves a caller confined to one project the web UI's reads, scoped by the project
/// selector each one carries.
struct ReadScope;

impl BrowserScope for ReadScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        is_ui_read(method, path).then_some(ObjectScope::ProjectSelector)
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
                PRUNE_PATH,
                post(move |State(state): State<S>, request: Request| async move {
                    prune::serve(context(&state), request).await
                }),
            )
    }

    fn claims(&self, parts: &Parts) -> bool {
        let (method, path) = (&parts.method, parts.uri.path());
        let admission = admission::of(parts);
        let served = if is_ui_read(method, path) {
            READ_CALLERS
        } else if method == Method::POST && path == PRUNE_PATH {
            PRUNE_CALLERS
        } else {
            return method == Method::GET
                && path == SYMBOL_PAIR_PATH
                && admission.class() == Some(CallerClass::ApiKey);
        };
        // The front door answers a refusal only on a claimed request and forwards the rest.
        matches!(admission, Admission::Rejected(_))
            || admission
                .class()
                .is_some_and(|class| served.contains(&class))
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&ReadScope)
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
