use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use gobby_core::admission::Admission;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ProjectQuery, Reply, StoreState, admission::confined, error, unavailable};
use crate::{
    config::GraphRead,
    graph::{
        crossrefs,
        reads::{self, ReadError, Scope},
    },
    store::MemoryStore,
};

pub(super) fn router() -> Router<StoreState> {
    Router::new()
        .route("/api/memories/graph", get(memory_graph))
        .route("/api/memories/graph/counts", get(counts))
        .route("/api/memories/graph/entities", get(entities))
        .route(
            "/api/memories/graph/entities/{entity_key}/neighbors",
            get(neighbors),
        )
}

#[derive(Deserialize)]
struct MemoryGraphQuery {
    project_id: Option<String>,
    memory_limit: Option<String>,
}

#[derive(Deserialize)]
struct EntityGraphQuery {
    project_id: Option<String>,
    limit: Option<String>,
    relationship_limit: Option<String>,
}

async fn memory_graph(
    State(state): State<StoreState>,
    admission: Option<Extension<Admission>>,
    Query(query): Query<MemoryGraphQuery>,
) -> Reply {
    let limit = integer(
        query.memory_limit.as_deref(),
        "memory_limit",
        200,
        1,
        Some(1000),
    )
    .map_err(|detail| invalid_query(vec![detail]))?;
    let store = state.get().ok_or_else(unavailable)?;
    let project = confined(admission).or_else(|| query.project_id.filter(|id| !id.is_empty()));
    crossrefs::memory_graph(store, project.as_deref(), limit)
        .await
        .map(Json)
        .map_err(|cause| {
            log::warn!("Memory graph read failed: {cause}");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Memory graph lookup failed",
            )
        })
}

async fn counts(
    State(state): State<StoreState>,
    admission: Option<Extension<Admission>>,
    Query(query): Query<ProjectQuery>,
) -> Reply {
    let (_, config) = graph_store(&state)?;
    reads::counts(config, scope(admission, query.project_id))
        .await
        .map(Json)
        .map_err(|failure| {
            log::warn!("FalkorDB graph counts failed: {failure:?}");
            let detail = match failure {
                ReadError::Unreachable(_) => "FalkorDB unreachable",
                ReadError::Failed(_) | ReadError::Backing | ReadError::NotFound => {
                    "Graph count lookup failed"
                }
            };
            error(StatusCode::INTERNAL_SERVER_ERROR, detail)
        })
}

async fn entities(
    State(state): State<StoreState>,
    admission: Option<Extension<Admission>>,
    Query(query): Query<EntityGraphQuery>,
) -> Reply {
    let limit = integer(query.limit.as_deref(), "limit", 500, 0, None);
    let relationships = integer(
        query.relationship_limit.as_deref(),
        "relationship_limit",
        2000,
        0,
        None,
    );
    let (limit, relationships) = match (limit, relationships) {
        (Ok(limit), Ok(relationships)) => (limit, relationships),
        (Err(first), Err(second)) => return Err(invalid_query(vec![first, second])),
        (Err(detail), _) | (_, Err(detail)) => return Err(invalid_query(vec![detail])),
    };
    let (store, config) = graph_store(&state)?;
    let (entity_ceiling, relationship_ceiling) = store.graph_limits();
    reads::entities(
        store,
        config,
        scope(admission, query.project_id),
        bounded(limit, entity_ceiling),
        bounded(relationships, relationship_ceiling),
    )
    .await
    .map(Json)
    .map_err(|failure| graph_failure(failure, "Entity graph lookup failed"))
}

async fn neighbors(
    State(state): State<StoreState>,
    admission: Option<Extension<Admission>>,
    Path(key): Path<String>,
    Query(query): Query<ProjectQuery>,
) -> Reply {
    let (store, config) = graph_store(&state)?;
    reads::neighbors(store, config, scope(admission, query.project_id), key)
        .await
        .map(Json)
        .map_err(|failure| graph_failure(failure, "Entity neighbor lookup failed"))
}

/// A confined caller reads its own project and global rows; any other caller keeps its selector.
fn scope(admission: Option<Extension<Admission>>, selector: Option<String>) -> Scope {
    confined(admission).map_or(Scope::Selector(selector), Scope::Confined)
}

fn bounded(requested: i64, ceiling: i64) -> i64 {
    if requested == 0 {
        ceiling
    } else {
        requested.min(ceiling)
    }
}

fn graph_store(state: &StoreState) -> Result<(&MemoryStore, GraphRead), (StatusCode, Json<Value>)> {
    let not_configured = || error(StatusCode::NOT_FOUND, "FalkorDB not configured");
    let store = state.get().ok_or_else(not_configured)?;
    let graph = store.settings().graph_store().ok_or_else(not_configured)?;
    Ok((store, graph))
}

fn graph_failure(failure: ReadError, public: &str) -> (StatusCode, Json<Value>) {
    match failure {
        ReadError::NotFound => error(StatusCode::NOT_FOUND, "Not Found"),
        // The backing lookup already logged its cause.
        ReadError::Backing => error(StatusCode::INTERNAL_SERVER_ERROR, public),
        ReadError::Unreachable(cause) => {
            log::warn!("FalkorDB entity graph read failed: {cause:?}");
            error(StatusCode::BAD_GATEWAY, "FalkorDB unreachable")
        }
        ReadError::Failed(cause) => {
            log::warn!("FalkorDB entity graph read failed: {cause:?}");
            error(StatusCode::INTERNAL_SERVER_ERROR, public)
        }
    }
}

fn invalid_query(detail: Vec<Value>) -> (StatusCode, Json<Value>) {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": detail})),
    )
}

fn integer(
    input: Option<&str>,
    field: &str,
    default: i64,
    min: i64,
    max: Option<i64>,
) -> Result<i64, Value> {
    let Some(input) = input else {
        return Ok(default);
    };
    let value: i64 = input.trim().parse().map_err(|_| {
        json!({
            "type": "int_parsing", "loc": ["query", field],
            "msg": "Input should be a valid integer, unable to parse string as an integer",
            "input": input,
        })
    })?;
    if value < min {
        return Err(json!({
            "type": "greater_than_equal", "loc": ["query", field],
            "msg": format!("Input should be greater than or equal to {min}"),
            "input": input, "ctx": {"ge": min},
        }));
    }
    if let Some(max) = max.filter(|max| value > *max) {
        return Err(json!({
            "type": "less_than_equal", "loc": ["query", field],
            "msg": format!("Input should be less than or equal to {max}"),
            "input": input, "ctx": {"le": max},
        }));
    }
    Ok(value)
}
