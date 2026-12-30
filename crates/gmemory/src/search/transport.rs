use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use gobby_core::{
    ai::embeddings::embed_one,
    config::EmbeddingConfig,
    falkor::GraphClient,
    loopback::dial_localhost_as_loopback,
    qdrant::{self, SearchRequest},
};
use serde_json::{Value, json};

use super::{RankedLeg, Search, VECTOR_TIMEOUT, Vectors, retrieve_candidate_vectors};
use crate::{
    config::{GraphRead, VectorRead},
    graph::{
        DIRECT_LINKS, GraphQueryError, GraphReader, GraphSearch, GraphSearchResult, NEIGHBORS,
        VECTOR_QUERY,
    },
};

const GRAPH_SOCKET_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) fn embed(config: &EmbeddingConfig, text: &str, dim: u32) -> Option<Vec<f32>> {
    let timeout = Duration::from_secs(config.timeout_seconds);
    let client = dial_localhost_as_loopback(reqwest::blocking::Client::builder())
        .timeout(timeout)
        .build()
        .ok()?;
    let text = format!(
        "{}{text}",
        config.query_prefix.as_deref().unwrap_or_default()
    );
    let embedding = embed_one(&client, config, &text).ok()?;
    (embedding.len() == dim as usize).then_some(embedding)
}

pub(super) fn vector_filter(request: &Search<'_>) -> Option<Value> {
    let mut must = Vec::new();
    if let Some(memory_type) = request.memory_type {
        must.push(condition("memory_type", json!(memory_type.as_str())));
    }
    if let Some(project) = request.project_id {
        let project = condition("project_id", json!(project));
        if request.include_global {
            let mut filter = json!({"should": [project, condition("is_global", json!(true))]});
            if !must.is_empty() {
                filter["must"] = json!(must);
            }
            return Some(filter);
        }
        must.push(project);
        must.push(condition("is_global", json!(false)));
    }
    (!must.is_empty()).then(|| json!({"must": must}))
}

fn condition(field: &str, value: Value) -> Value {
    json!({"key": field, "match": {"value": value}})
}

pub(super) async fn semantic(
    vector: &VectorRead,
    embedding: &[f32],
    limit: usize,
    filter: Option<Value>,
) -> Option<RankedLeg> {
    let config = vector.qdrant.clone();
    let collection = vector.collection.clone();
    let request = SearchRequest {
        vector: embedding.to_vec(),
        limit,
        filter,
    };
    match tokio::task::spawn_blocking(move || {
        qdrant::search_scores_with_timeout(&config, &collection, request, VECTOR_TIMEOUT)
    })
    .await
    {
        Ok(Ok(hits)) => Some(hits),
        _ => {
            tracing::info!("Memory vector search unavailable, using other search legs");
            None
        }
    }
}

pub(super) async fn candidate_vectors(vector: &VectorRead, ids: Vec<String>) -> Vectors {
    if ids.is_empty() {
        return Vectors::new();
    }
    let config = vector.qdrant.clone();
    let collection = vector.collection.clone();
    match tokio::task::spawn_blocking(move || {
        retrieve_candidate_vectors(&config, &collection, &ids)
    })
    .await
    {
        Ok(Ok(vectors)) => vectors,
        _ => {
            tracing::debug!("Memory candidate vectors unavailable");
            Vectors::new()
        }
    }
}

#[derive(Default)]
pub(super) struct GraphMemo {
    hops: HashMap<String, Vec<Value>>,
}

pub(super) async fn graph(
    reader: &GraphReader,
    config: Option<&GraphRead>,
    embedding: &[f32],
    request: &Search<'_>,
    limit: usize,
    memo: &mut GraphMemo,
) -> GraphSearchResult {
    let Some(config) = config.cloned() else {
        return GraphSearchResult::default();
    };
    let mut reader = reader.with_tuning(config.tuning.clone());
    let project_id = request.project_id.map(str::to_owned);
    let include_global = request.include_global;
    let embedding = embedding.to_vec();
    let mut local_memo = std::mem::take(memo);
    let result = tokio::task::spawn_blocking(move || {
        let request = GraphSearch {
            embedding: &embedding,
            project_id: project_id.as_deref(),
            include_global,
            limit,
            min_score: config.min_score,
            expand_clusters: config.expand_clusters,
        };
        let mut primary_client = None;
        let mut traversal_start = None;
        let result = reader.search_with_clock(&request, Instant::now, |cypher, params| {
            let cache_key = (cypher == NEIGHBORS).then(|| params.to_string());
            if let Some(rows) = cache_key.as_ref().and_then(|key| local_memo.hops.get(key)) {
                return Ok(rows.clone());
            }
            let rows = if matches!(cypher, VECTOR_QUERY | DIRECT_LINKS) {
                if primary_client.is_none() {
                    primary_client = Some(open_graph(&config, GRAPH_SOCKET_TIMEOUT)?);
                }
                run_cypher(
                    primary_client
                        .as_mut()
                        .ok_or(GraphQueryError::Unavailable)?,
                    cypher,
                    params,
                    None,
                )?
            } else {
                let start = *traversal_start.get_or_insert_with(Instant::now);
                let remaining = || {
                    config
                        .traversal_timeout
                        .checked_sub(start.elapsed())
                        .filter(|time| !time.is_zero())
                        .map(|time| time.min(GRAPH_SOCKET_TIMEOUT))
                        .ok_or(GraphQueryError::Timeout)
                };
                let mut client = open_graph(&config, remaining()?)?;
                let rows = run_cypher(&mut client, cypher, params, Some(remaining()?))?;
                if start.elapsed() >= config.traversal_timeout {
                    return Err(GraphQueryError::Timeout);
                }
                rows
            };
            if let Some(key) = cache_key {
                local_memo.hops.insert(key, rows.clone());
            }
            Ok(rows)
        });
        (result, local_memo)
    })
    .await;
    if let Ok((result, updated)) = result {
        *memo = updated;
        result
    } else {
        tracing::warn!("Memory graph search worker failed");
        GraphSearchResult::default()
    }
}

/// Delete a memory's node and then the entities of its scope that nothing else refers to.
pub(crate) fn remove_memory_node(
    config: &GraphRead,
    memory_id: &str,
    project_id: &str,
    is_global: bool,
    budget: Duration,
) -> Result<(), GraphQueryError> {
    let budget = budget.min(GRAPH_SOCKET_TIMEOUT);
    let mut client = open_graph(config, budget)?;
    let mut run =
        |cypher: &str, params: Value| run_cypher(&mut client, cypher, &params, Some(budget));
    run(
        "MATCH (m:Memory {memory_id: $memory_id}) DETACH DELETE m",
        json!({"memory_id": memory_id}),
    )?;
    let (scope, params) = if is_global {
        ("e.is_global = true", json!({}))
    } else {
        (
            "e.project_id = $project_id AND e.is_global = false",
            json!({"project_id": project_id}),
        )
    };
    let orphans = format!(
        "MATCH (e:_Entity) WHERE {scope} AND NOT (e)-[:MENTIONED_IN]->(:Memory) \
         AND NOT (e)-[:RELATES_TO_CODE]->(:CodeSymbol)"
    );
    run(&format!("{orphans} DETACH DELETE e"), params)?;
    Ok(())
}

pub(crate) fn open_graph(
    config: &GraphRead,
    connect_timeout: Duration,
) -> Result<GraphClient, GraphQueryError> {
    if config.config.password.is_none() {
        return Err(GraphQueryError::Unavailable);
    }
    GraphClient::from_config_with_timeouts(
        &config.config,
        &config.name,
        connect_timeout,
        GRAPH_SOCKET_TIMEOUT,
    )
    .map_err(|error| {
        graph_error(
            &error,
            error.chain().any(|cause| cause.is::<std::io::Error>()),
        )
    })
}

pub(crate) fn run_cypher(
    client: &mut GraphClient,
    cypher: &str,
    params: &Value,
    socket_budget: Option<Duration>,
) -> Result<Vec<Value>, GraphQueryError> {
    let params = params
        .as_object()
        .ok_or(GraphQueryError::Unavailable)?
        .iter()
        .map(|(key, value)| (key.clone(), value.to_string()))
        .collect();
    let rows = match socket_budget {
        Some(budget) => client.query_with_socket_budget(cypher, Some(params), budget),
        None => client.query(cypher, Some(params)),
    };
    rows.map_err(|error| {
        graph_error(
            &error,
            error.chain().any(|cause| cause.is::<std::io::Error>()),
        )
    })
    .map(|rows| {
        rows.into_iter()
            .map(|row| Value::Object(row.into_iter().collect()))
            .collect()
    })
}

/// Classify a graph client failure. `transport` says whether an I/O error caused it: the
/// Redis client exposes one only when the connection itself failed, never for an error
/// reply from the store.
fn graph_error(error: &impl std::fmt::Display, transport: bool) -> GraphQueryError {
    let message = error.to_string().to_ascii_lowercase();
    if message.contains("timed out")
        || message.contains("timeout")
        || message.contains("operation would block")
        || message.contains("temporarily unavailable")
    {
        tracing::debug!("Memory graph query timed out");
        GraphQueryError::Timeout
    } else if !transport {
        tracing::debug!("Memory graph query unavailable");
        GraphQueryError::Rejected
    } else {
        tracing::debug!("Memory graph query unavailable");
        GraphQueryError::Unavailable
    }
}
