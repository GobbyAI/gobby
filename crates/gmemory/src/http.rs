pub(crate) mod admission;
mod graph_reads;
mod writes;

use std::sync::{Arc, OnceLock};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, Uri},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    search::Search,
    store::{ListFilter, MemoryLookup, MemoryStore, MemoryType, Visibility},
    write::policy::py_strip,
};

pub(crate) const PREFIX: &str = "/api/memories";
const STATS: &str = "/api/memories/stats";
const SEARCH: &str = "/api/memories/search";
type StoreState = Arc<OnceLock<MemoryStore>>;
type Reply = Result<Json<Value>, (StatusCode, Json<Value>)>;

pub(crate) fn record_request(uri: &Uri) -> bool {
    if uri.path() == PREFIX {
        return Query::<ListQuery>::try_from_uri(uri).is_ok();
    }
    if uri.path() == SEARCH {
        return Query::<SearchQuery>::try_from_uri(uri).is_ok();
    }
    let member = uri
        .path()
        .strip_prefix(PREFIX)
        .and_then(|suffix| suffix.strip_prefix('/'))
        .is_some_and(|id| !id.is_empty() && !id.contains('/') && !matches!(id, "graph" | "search"));
    member && Query::<ProjectQuery>::try_from_uri(uri).is_ok()
}

pub(crate) fn router<S: Clone + Send + Sync + 'static>(state: StoreState) -> Router<S> {
    Router::new()
        .route(PREFIX, get(list))
        .route(STATS, get(stats))
        .route(SEARCH, get(search))
        .route("/api/memories/{memory_id}", get(one))
        .merge(writes::router())
        .merge(graph_reads::router())
        .with_state(state)
}

#[derive(Deserialize)]
struct ProjectQuery {
    project_id: Option<String>,
}

#[derive(Deserialize)]
struct ListQuery {
    project_id: Option<String>,
    memory_type: Option<MemoryType>,
    limit: Option<i64>,
    offset: Option<i64>,
    tags_all: Option<String>,
    tags_any: Option<String>,
    tags_none: Option<String>,
    #[serde(default)]
    visibility: Visibility,
}

async fn list(State(state): State<StoreState>, Query(query): Query<ListQuery>) -> Reply {
    let store = state.get().ok_or_else(unavailable)?;
    store
        .list_with_tags(
            ListFilter {
                project_id: query.project_id.as_deref(),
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
    Path(id): Path<String>,
    Query(query): Query<ProjectQuery>,
) -> Reply {
    let store = state.get().ok_or_else(unavailable)?;
    match store
        .get_live_reference(&id, query.project_id.as_deref())
        .await
        .map_err(|_| internal_error())?
    {
        MemoryLookup::Found(record) => Ok(Json(record)),
        MemoryLookup::Missing => Err(error(StatusCode::NOT_FOUND, "Memory not found")),
        MemoryLookup::Ambiguous => {
            Err(error(StatusCode::CONFLICT, "Memory reference is ambiguous"))
        }
    }
}

async fn stats(State(state): State<StoreState>, Query(query): Query<ProjectQuery>) -> Reply {
    let store = state.get().ok_or_else(unavailable)?;
    store
        .stats(query.project_id.as_deref())
        .await
        .map(Json)
        .map_err(|_| internal_error())
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
    project_id: Option<String>,
    memory_type: Option<MemoryType>,
    limit: Option<i64>,
}

async fn search(State(state): State<StoreState>, Query(query): Query<SearchQuery>) -> Reply {
    let store = state.get().ok_or_else(unavailable)?;
    let results = crate::search::search(
        store,
        &Search {
            query: &query.q,
            embed_text: None,
            project_id: query.project_id.as_deref(),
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
    .map_err(|_| internal_error())?;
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
