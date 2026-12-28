use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    middleware,
    routing::get,
};
use gobby_core::admission::Admission;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    ProjectQuery, ReadyState, Reply, StoreState, admission, admit_ready, error, unavailable,
};
use crate::{
    config::GraphRead,
    graph::{
        crossrefs,
        reads::{self, ReadError},
    },
    mcp::surface::class,
    store::MemoryStore,
};

/// Graph reads preserve the caller gates. Graph and counts default an omitted selector
/// to a confined browser's project.
pub(super) fn router(ready: Option<ReadyState>) -> Router<StoreState> {
    let reads = Router::new()
        .route("/api/memories/graph", get(memory_graph))
        .route("/api/memories/graph/entities", get(entities))
        .route(
            "/api/memories/graph/entities/{entity_key}/neighbors",
            get(neighbors),
        );
    let counts = Router::new().route("/api/memories/graph/counts", get(counts));
    let ready_routes = |router: Router<StoreState>| match &ready {
        Some(ready) => {
            router.route_layer(middleware::from_fn_with_state(ready.clone(), admit_ready))
        }
        None => router,
    };
    ready_routes(reads)
        .route_layer(middleware::from_fn(admission::admit_read))
        .merge(ready_routes(counts).route_layer(middleware::from_fn(admission::admit_agent_read)))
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
    Extension(caller): Extension<Admission>,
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
    let project = query.project_id.filter(|id| !id.is_empty());
    crossrefs::memory_graph(
        store,
        admission::read_project(&caller, project.as_deref()),
        limit,
    )
    .await
    .map(Json)
    .map_err(|cause| {
        tracing::warn!(error_class = class(&cause), "Memory graph read failed");
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Memory graph lookup failed",
        )
    })
}

async fn counts(
    State(state): State<StoreState>,
    Extension(caller): Extension<Admission>,
    Query(query): Query<ProjectQuery>,
) -> Reply {
    let (_, config) = graph_store(&state).await?;
    let project = admission::read_project(&caller, query.project_id.as_deref()).map(str::to_owned);
    reads::counts(config, project)
        .await
        .map(Json)
        .map_err(|failure| {
            tracing::warn!(error_class = ?failure, "FalkorDB graph counts failed");
            let detail = match failure {
                ReadError::Unreachable(_) => "FalkorDB unreachable",
                ReadError::Failed(_) | ReadError::Backing => "Graph count lookup failed",
            };
            error(StatusCode::INTERNAL_SERVER_ERROR, detail)
        })
}

async fn entities(State(state): State<StoreState>, Query(query): Query<EntityGraphQuery>) -> Reply {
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
    let (store, config) = graph_store(&state).await?;
    let (entity_ceiling, relationship_ceiling) = store.graph_limits();
    reads::entities(
        store,
        config,
        query.project_id,
        bounded(limit, entity_ceiling),
        bounded(relationships, relationship_ceiling),
    )
    .await
    .map(Json)
    .map_err(|failure| graph_failure(failure, "Entity graph lookup failed"))
}

async fn neighbors(
    State(state): State<StoreState>,
    Path(key): Path<String>,
    Query(query): Query<ProjectQuery>,
) -> Reply {
    let (store, config) = graph_store(&state).await?;
    reads::neighbors(store, config, query.project_id, key)
        .await
        .map(Json)
        .map_err(|failure| graph_failure(failure, "Entity neighbor lookup failed"))
}

fn bounded(requested: i64, ceiling: i64) -> i64 {
    if requested == 0 {
        ceiling
    } else {
        requested.min(ceiling)
    }
}

async fn graph_store(
    state: &StoreState,
) -> Result<(&MemoryStore, GraphRead), (StatusCode, Json<Value>)> {
    let not_configured = || error(StatusCode::NOT_FOUND, "FalkorDB not configured");
    let store = state.get().ok_or_else(not_configured)?;
    let graph = store.settings().graph_store().ok_or_else(not_configured)?;
    let graph = graph
        .resolve(store.family_context())
        .await
        .map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "FalkorDB unreachable"))?;
    Ok((store, graph))
}

fn graph_failure(failure: ReadError, public: &str) -> (StatusCode, Json<Value>) {
    match failure {
        ReadError::Unreachable(cause) => {
            tracing::warn!(error_class = ?cause, "FalkorDB entity graph read failed");
            error(StatusCode::BAD_GATEWAY, "FalkorDB unreachable")
        }
        ReadError::Failed(cause) => {
            tracing::warn!(error_class = ?cause, "FalkorDB entity graph read failed");
            error(StatusCode::INTERNAL_SERVER_ERROR, public)
        }
        // The backing lookup already logged the failure.
        ReadError::Backing => error(StatusCode::INTERNAL_SERVER_ERROR, public),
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
