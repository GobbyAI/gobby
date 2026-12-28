pub(crate) mod admission;
mod graph_reads;
mod query;
mod writes;

use std::sync::{Arc, OnceLock};

use axum::{
    Extension, Json, Router,
    extract::{Path, Request, State},
    http::{Method, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use gobby_core::admission::Admission;
use serde::Deserialize;
use serde_json::{Value, json};

use self::query::Fields;
use crate::{
    projection_repair::Gate,
    search::Search,
    store::{ListFilter, MemoryLookup, MemoryStore, MemoryType, Visibility},
    write::policy::py_strip,
};

pub(crate) const PREFIX: &str = "/api/memories";
const STATS: &str = "/api/memories/stats";
const SEARCH: &str = "/api/memories/search";
type StoreState = Arc<OnceLock<MemoryStore>>;
pub(crate) type ReadyState = (StoreState, Arc<OnceLock<Gate>>);
type Reply = Result<Json<Value>, (StatusCode, Json<Value>)>;

/// Which of the 11 record rows a method and path name.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Row {
    List,
    Search,
    Stats,
    One,
    Write,
}

/// The record row a method and path name, if any. A first segment that names another
/// memory route is a literal, never a record id, whatever the method.
pub(crate) fn record_row(method: &Method, path: &str) -> Option<Row> {
    let read = *method == Method::GET;
    match path {
        PREFIX if read => return Some(Row::List),
        PREFIX if *method == Method::POST => return Some(Row::Write),
        SEARCH if read => return Some(Row::Search),
        STATS if read => return Some(Row::Stats),
        _ => {}
    }
    let tail = path.strip_prefix(PREFIX)?.strip_prefix('/')?;
    let (id, action) = match tail.split_once('/') {
        Some((id, action)) => (id, Some(action)),
        None => (tail, None),
    };
    if id.is_empty() || LITERALS.contains(&id) {
        return None;
    }
    match (method, action) {
        (&Method::GET, None) => Some(Row::One),
        (&Method::PUT | &Method::DELETE, None) => Some(Row::Write),
        (&Method::POST, Some("restore" | "promote" | "demote" | "move")) => Some(Row::Write),
        _ => None,
    }
}

/// Whether the request is a record row. The family answers every record row; a read whose
/// query fails Python's validation gets Python's 422 (`query.rs`).
pub(crate) fn record_request(method: &Method, uri: &Uri) -> bool {
    record_row(method, uri.path()).is_some()
}

pub(crate) fn graph_read_request(method: &Method, path: &str) -> bool {
    *method == Method::GET
        && match path.strip_prefix("/api/memories/graph") {
            Some("" | "/counts" | "/entities") => true,
            Some(rest) => rest
                .strip_prefix("/entities/")
                .and_then(|tail| tail.strip_suffix("/neighbors"))
                .is_some_and(|key| !key.is_empty() && !key.contains('/')),
            None => false,
        }
}

/// The first segments of the other memory routes under the prefix.
const LITERALS: [&str; 7] = [
    "graph",
    "search",
    "stats",
    "reconcile",
    "invalidate",
    "embeddings",
    "crossrefs",
];

pub(crate) fn router<S: Clone + Send + Sync + 'static>(
    state: StoreState,
    gate: Option<Arc<OnceLock<Gate>>>,
) -> Router<S> {
    let reads = Router::new()
        .route(PREFIX, get(list))
        .route(STATS, get(stats))
        .route(SEARCH, get(search))
        .route("/api/memories/{memory_id}", get(one));
    let writes = writes::router();
    let ready = gate.map(|gate| (Arc::clone(&state), gate));
    let (reads, writes) = if let Some(ready) = ready.clone() {
        (
            reads.route_layer(middleware::from_fn_with_state(ready.clone(), admit_ready)),
            writes
                .route_layer(middleware::from_fn_with_state(ready, admit_ready))
                .route_layer(middleware::from_fn(writes::admit_write)),
        )
    } else {
        (reads, writes)
    };
    reads
        .route_layer(middleware::from_fn(admission::admit_read))
        .merge(writes)
        .merge(graph_reads::router(ready))
        .with_state(state)
}

pub(crate) async fn admit_ready(
    State((store, gate)): State<ReadyState>,
    request: Request,
    next: Next,
) -> Response {
    if gate.get().is_some_and(Gate::admits)
        && store
            .get()
            .is_some_and(|store| store.family_context().config_epoch().revision > 0)
    {
        next.run(request).await
    } else {
        not_ready().into_response()
    }
}

pub(crate) fn not_ready() -> (StatusCode, Json<Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"code": "memory_unavailable", "detail": "Memory service unavailable"})),
    )
}

/// The graph reads' project selector (`graph_reads.rs`).
#[derive(Deserialize)]
struct ProjectQuery {
    project_id: Option<String>,
}

/// The `project_id` of stats and one, which never fails validation.
fn project_query(uri: &Uri) -> Option<String> {
    Fields::of(uri).string("project_id")
}

struct ListQuery {
    project_id: Option<String>,
    memory_type: Option<MemoryType>,
    limit: Option<i64>,
    offset: Option<i64>,
    visibility: Visibility,
    tags_all: Option<String>,
    tags_any: Option<String>,
    tags_none: Option<String>,
}

impl ListQuery {
    /// Python's `list_memories` signature order; the tag filters (#26683) never fail.
    fn parse(uri: &Uri) -> Result<Self, (StatusCode, Json<Value>)> {
        let mut fields = Fields::of(uri);
        let query = Self {
            project_id: fields.string("project_id"),
            memory_type: fields.memory_type(),
            limit: fields.int("limit"),
            offset: fields.int("offset"),
            visibility: fields.visibility(),
            tags_all: fields.string("tags_all"),
            tags_any: fields.string("tags_any"),
            tags_none: fields.string("tags_none"),
        };
        fields.finish().map(|()| query)
    }
}

async fn list(
    State(state): State<StoreState>,
    Extension(caller): Extension<Admission>,
    uri: Uri,
) -> Reply {
    let query = ListQuery::parse(&uri)?;
    let store = state.get().ok_or_else(unavailable)?;
    store
        .list_with_tags(
            ListFilter {
                project_id: admission::read_project(&caller, query.project_id.as_deref()),
                memory_type: query.memory_type,
                limit: query.limit.unwrap_or(50),
                offset: query.offset.unwrap_or_default(),
                visibility: query.visibility,
            },
            &parse_tags(query.tags_all.as_deref()),
            &parse_tags(query.tags_any.as_deref()),
            &parse_tags(query.tags_none.as_deref()),
        )
        .await
        .map(Json)
        .map_err(|_| internal_error())
}

fn parse_tags(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(',')
        .map(py_strip)
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned)
        .collect()
}

async fn one(
    State(state): State<StoreState>,
    Extension(caller): Extension<Admission>,
    Path(id): Path<String>,
    uri: Uri,
) -> Reply {
    let project_id = project_query(&uri);
    let store = state.get().ok_or_else(unavailable)?;
    match store
        .get_live_reference(&id, admission::read_project(&caller, project_id.as_deref()))
        .await
        .map_err(|_| internal_error())?
    {
        MemoryLookup::Found(record) => Ok(Json(record)),
        MemoryLookup::Missing => Err(error(StatusCode::NOT_FOUND, "Memory not found")),
        MemoryLookup::Ambiguous(candidates) => Err((
            StatusCode::CONFLICT,
            Json(json!({"detail": "Memory reference is ambiguous", "candidates": candidates})),
        )),
    }
}

async fn stats(
    State(state): State<StoreState>,
    Extension(caller): Extension<Admission>,
    uri: Uri,
) -> Reply {
    let project_id = project_query(&uri);
    let store = state.get().ok_or_else(unavailable)?;
    store
        .stats(admission::read_project(&caller, project_id.as_deref()))
        .await
        .map(Json)
        .map_err(|_| internal_error())
}

struct SearchQuery {
    q: String,
    project_id: Option<String>,
    memory_type: Option<MemoryType>,
    limit: Option<i64>,
}

impl SearchQuery {
    /// Python's `search_memories` signature order.
    fn parse(uri: &Uri) -> Result<Self, (StatusCode, Json<Value>)> {
        let mut fields = Fields::of(uri);
        let query = Self {
            q: fields.required("q"),
            project_id: fields.string("project_id"),
            memory_type: fields.memory_type(),
            limit: fields.int("limit"),
        };
        fields.finish().map(|()| query)
    }
}

async fn search(
    State(state): State<StoreState>,
    Extension(caller): Extension<Admission>,
    uri: Uri,
) -> Reply {
    let query = SearchQuery::parse(&uri)?;
    let store = state.get().ok_or_else(unavailable)?;
    let results = crate::search::search(
        store,
        &Search {
            query: &query.q,
            embed_text: None,
            project_id: admission::read_project(&caller, query.project_id.as_deref()),
            include_global: true,
            memory_type: query.memory_type,
            limit: query.limit.unwrap_or(10).max(0) as usize,
            min_score: 0.0,
            tags_all: &[],
            tags_any: &[],
            tags_none: &[],
        },
    )
    .await
    .map_err(|error| match error {
        crate::store::StoreError::InvalidEmbeddingDimension => not_ready(),
        _ => internal_error(),
    })?;
    Ok(Json(
        json!({"query": query.q, "count": results.len(), "results": results}),
    ))
}

fn error(status: StatusCode, detail: &str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"detail": detail})))
}

fn unavailable() -> (StatusCode, Json<Value>) {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Memory service unavailable",
    )
}

fn internal_error() -> (StatusCode, Json<Value>) {
    error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}
