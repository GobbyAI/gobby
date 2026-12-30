mod clustering;
mod code_linker;
pub(crate) mod crossrefs;
mod densify;
mod extraction;
#[path = "maintenance.rs"]
mod maintenance;
#[path = "prompts.rs"]
pub(crate) mod prompts;
pub(crate) mod reads;
pub(crate) mod writer;

#[doc(hidden)]
pub use maintenance::{GraphQueue, MaintenanceCoordination};
pub(crate) use maintenance::{
    Maintenance, MaintenanceBinding, dream_vectors, maintenance_claims, maintenance_router,
    status_claims,
};

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

/// A project-scoped candidate entity and its stored embedding.
pub struct EntityVector<'a> {
    pub key: &'a str,
    pub project_id: Option<&'a str>,
    pub vector: &'a [f32],
}

/// Rank vectors of the active dimension from a selected project and its globals.
pub fn rank_entity_vectors<'a>(
    query: &[f32],
    entities: &[EntityVector<'a>],
    project_id: Option<&str>,
    include_global: bool,
    limit: usize,
    min_score: f64,
) -> Vec<(&'a str, f64)> {
    let mut matches: Vec<_> = entities
        .iter()
        .filter(|entity| match entity.project_id {
            None => include_global,
            Some(owner) => Some(owner) == project_id,
        })
        .filter_map(|entity| {
            let score = cosine(query, entity.vector)?;
            (score >= min_score).then_some((entity.key, score))
        })
        .collect();
    matches.sort_by(|left, right| right.1.total_cmp(&left.1));
    matches.truncate(limit);
    matches
}

pub(crate) fn cosine(left: &[f32], right: &[f32]) -> Option<f64> {
    if left.len() != right.len() {
        return None;
    }
    let (dot, left_norm, right_norm) = left.iter().zip(right).fold(
        (0.0, 0.0, 0.0),
        |(dot, left_norm, right_norm), (&left, &right)| {
            let (left, right) = (f64::from(left), f64::from(right));
            (
                dot + left * right,
                left_norm + left * left,
                right_norm + right * right,
            )
        },
    );
    let score = dot / (left_norm.sqrt() * right_norm.sqrt());
    score.is_finite().then_some(score)
}

/// Combine direct links and already-scoped expansion candidates for search.
pub fn merge_graph_memories(
    direct: &[(&str, f64)],
    related: &[&str],
    seed_max_score: f64,
    limit: usize,
) -> Vec<(String, f64)> {
    let mut order = Vec::new();
    let mut scores = HashMap::<&str, f64>::new();
    for (id, score) in direct
        .iter()
        .copied()
        .chain(related.iter().map(|&id| (id, seed_max_score * 0.9)))
    {
        scores
            .entry(id)
            .and_modify(|best| *best = best.max(score))
            .or_insert_with(|| {
                order.push(id);
                score
            });
    }
    order
        .into_iter()
        .take(limit)
        .map(|id| (id.to_owned(), scores[id]))
        .collect()
}

/// A graph query failure classified at the transport boundary.
#[derive(Debug, PartialEq, Eq)]
pub enum GraphQueryError {
    Timeout,
    Unavailable,
    /// The store answered the query with an error.
    Rejected,
}

/// Inputs to the scoped entity search and related-memory expansion.
pub struct GraphSearch<'a> {
    pub embedding: &'a [f32],
    pub project_id: Option<&'a str>,
    pub include_global: bool,
    pub limit: usize,
    pub min_score: f64,
    pub expand_clusters: bool,
}

/// Ranked graph hits and the admitting edge diagnostics for traversed hits.
#[derive(Default)]
pub struct GraphSearchResult {
    pub scored: Vec<(String, f64)>,
    pub component_map: BTreeMap<String, Value>,
}

/// Owns the traversal state across memory searches.
#[derive(Clone, Default)]
pub struct GraphReader {
    breaker: Arc<Mutex<TraversalBreaker>>,
    tuning: GraphTuning,
}

#[derive(Clone)]
pub(crate) struct GraphTuning {
    pub cluster_per_entity: usize,
    pub edge_half_life_days: f64,
    pub cooccur_alpha: f64,
    pub cooccur_support_cap: u64,
}

impl Default for GraphTuning {
    fn default() -> Self {
        Self {
            cluster_per_entity: 3,
            edge_half_life_days: 0.0,
            cooccur_alpha: 0.5,
            cooccur_support_cap: 5,
        }
    }
}

#[derive(Default)]
struct TraversalBreaker {
    timeouts: usize,
    disabled_until: Option<Instant>,
}

type QueryResult = Result<Vec<Value>, GraphQueryError>;

pub(crate) const VECTOR_QUERY: &str = "MATCH (node:_Entity)
    WHERE ((node.project_id = $project_id AND node.is_global = false)
      OR ($include_global AND node.is_global = true))
      AND node.embedding IS NOT NULL AND node.embedding_dim = $dim
    WITH node, vec.cosineDistance(node.embedding, vecf32($embedding)) AS distance
    WHERE (1.0 - distance) >= $min_score
    RETURN node.entity_key AS entity_key, node.name AS name,
           node.project_id AS project_id, (1.0 - distance) AS score,
           node.entity_type AS entity_type, labels(node) AS labels
    ORDER BY distance ASC LIMIT $limit";

pub(crate) const DIRECT_LINKS: &str = "UNWIND $entity_keys AS entity_key
    MATCH (e:_Entity {entity_key: entity_key}) WITH entity_key, e
    MATCH (e)-[:MENTIONED_IN]->(m:Memory)
    WHERE ((e.project_id = $project_id AND e.is_global = false)
      OR ($include_global AND e.is_global = true))
      AND ((m.project_id = $project_id AND m.is_global = false)
      OR ($include_global AND m.is_global = true))
    RETURN entity_key, m.memory_id AS memory_id
    ORDER BY m.updated_at DESC LIMIT $memory_link_limit";

pub(crate) const NEIGHBORS: &str = "UNWIND $source_keys AS source_key
    MATCH (start:_Entity {entity_key: source_key}) WITH source_key, start
    MATCH (start)-[r]-(neighbor:_Entity)
    WHERE ((start.project_id = $project_id AND start.is_global = false)
      OR ($include_global AND start.is_global = true))
      AND ((neighbor.project_id = $project_id AND neighbor.is_global = false)
      OR ($include_global AND neighbor.is_global = true))
      AND NOT (type(r) IN $excluded_relationship_types)
    RETURN source_key, neighbor.entity_key AS related_entity_key,
      coalesce(r.weight, 1.0) AS edge_weight, r.weight AS raw_weight,
      r.support AS edge_support, r.updated_at AS updated_at";

const CLUSTERS: &str = "UNWIND $source_keys AS source_key WITH source_key
    MATCH (source:_Entity {entity_key: source_key})
    WHERE ((source.project_id = $project_id AND source.is_global = false)
      OR ($include_global AND source.is_global = true))
      AND source.cluster_id IS NOT NULL AND source.cluster_id >= 0
    MATCH (candidate:_Entity {cluster_id: source.cluster_id})
    WHERE ((candidate.project_id = $project_id AND candidate.is_global = false)
      OR ($include_global AND candidate.is_global = true))
      AND candidate.cluster_id IS NOT NULL AND candidate.cluster_id >= 0
      AND NOT (candidate.entity_key IN $excluded_keys)
    RETURN DISTINCT candidate.entity_key AS entity_key, candidate.cluster_id AS cluster_id
    ORDER BY cluster_id ASC, entity_key ASC LIMIT $limit";

const RELATED_LINKS: &str = "UNWIND $entity_keys AS entity_key
    MATCH (e:_Entity {entity_key: entity_key}) WITH e
    MATCH (e)-[:MENTIONED_IN]->(m:Memory)
    WHERE ((e.project_id = $project_id AND e.is_global = false)
      OR ($include_global AND e.is_global = true))
      AND ((m.project_id = $project_id AND m.is_global = false)
      OR ($include_global AND m.is_global = true))
    RETURN DISTINCT m.memory_id AS memory_id, m.updated_at AS updated_at
    ORDER BY updated_at DESC LIMIT $limit";

const EDGE_ATTRIBUTION: &str = "UNWIND $entity_keys AS entity_key
    MATCH (e:_Entity {entity_key: entity_key}) WITH e
    MATCH (e)-[:MENTIONED_IN]->(m:Memory)
    WHERE m.memory_id IN $memory_ids
      AND ((e.project_id = $project_id AND e.is_global = false)
      OR ($include_global AND e.is_global = true))
    RETURN e.entity_key AS entity_key, m.memory_id AS memory_id";

impl GraphReader {
    pub(crate) fn with_tuning(&self, tuning: GraphTuning) -> Self {
        Self {
            breaker: self.breaker.clone(),
            tuning,
        }
    }

    pub fn search(
        &mut self,
        request: &GraphSearch<'_>,
        now: Instant,
        query: impl FnMut(&str, &Value) -> QueryResult,
    ) -> GraphSearchResult {
        self.search_with_clock(request, || now, query)
    }

    pub(crate) fn search_with_clock(
        &mut self,
        request: &GraphSearch<'_>,
        clock: impl Fn() -> Instant,
        mut query: impl FnMut(&str, &Value) -> QueryResult,
    ) -> GraphSearchResult {
        if request.limit == 0 {
            return GraphSearchResult::default();
        }
        let mut scoped = |cypher: &str, mut params: Value| {
            params["project_id"] = json!(request.project_id);
            params["include_global"] = json!(request.include_global);
            query(cypher, &params)
        };
        let Ok(rows) = scoped(
            VECTOR_QUERY,
            json!({
                "embedding": request.embedding, "dim": request.embedding.len(),
                "min_score": request.min_score, "limit": request.limit,
            }),
        ) else {
            return GraphSearchResult::default();
        };

        let scoped_entities: Vec<_> = rows
            .iter()
            .filter_map(|row| {
                let visible = match row.get("project_id")? {
                    Value::Null => request.include_global,
                    Value::String(project) => Some(project.as_str()) == request.project_id,
                    _ => false,
                };
                visible.then_some((nonempty(row, "entity_key")?, row))
            })
            .collect();
        if scoped_entities.is_empty() {
            return GraphSearchResult::default();
        }
        let keys: Vec<_> = scoped_entities.iter().map(|(key, _)| *key).collect();
        let links = scoped(
            DIRECT_LINKS,
            json!({
                "entity_keys": keys, "memory_link_limit": request.limit.saturating_mul(4),
            }),
        )
        .unwrap_or_default();
        let mut links_by_entity = HashMap::<&str, Vec<&str>>::new();
        for link in &links {
            if let (Some(key), Some(id)) =
                (nonempty(link, "entity_key"), nonempty(link, "memory_id"))
            {
                links_by_entity.entry(key).or_default().push(id);
            }
        }
        let mut direct = Vec::new();
        let mut seeds = Vec::new();
        let mut seed_max_score = 0.0_f64;
        for (key, entity) in scoped_entities {
            if nonempty(entity, "name").is_none() {
                continue;
            }
            let score = entity["score"].as_f64().unwrap_or_default();
            if seeds.len() < 8 && !seeds.contains(&key) {
                seeds.push(key);
                seed_max_score = seed_max_score.max(score);
            }
            if let Some(ids) = links_by_entity.get(key) {
                direct.extend(ids.iter().map(|id| (*id, score)));
            }
        }
        let (related, mut component_map) = self.expand(request, clock, &seeds, &mut scoped);
        let related_refs: Vec<_> = related.iter().map(String::as_str).collect();
        let scored = merge_graph_memories(&direct, &related_refs, seed_max_score, request.limit);
        let direct_ids: HashSet<_> = direct.iter().map(|(id, _)| *id).collect();
        let returned: HashSet<_> = scored.iter().map(|(id, _)| id.as_str()).collect();
        component_map
            .retain(|id, _| returned.contains(id.as_str()) && !direct_ids.contains(id.as_str()));
        GraphSearchResult {
            scored,
            component_map,
        }
    }

    fn expand(
        &self,
        request: &GraphSearch<'_>,
        clock: impl Fn() -> Instant,
        seeds: &[&str],
        query: &mut impl FnMut(&str, Value) -> QueryResult,
    ) -> (Vec<String>, BTreeMap<String, Value>) {
        if seeds.is_empty()
            || self.breaker.lock().is_ok_and(|state| {
                state
                    .disabled_until
                    .is_some_and(|deadline| clock() < deadline)
            })
        {
            return Default::default();
        }
        let result = self.traverse(request, seeds, query);
        if let Ok(mut breaker) = self.breaker.lock() {
            match &result {
                Ok(_) | Err(GraphQueryError::Unavailable | GraphQueryError::Rejected) => {
                    *breaker = TraversalBreaker::default();
                }
                Err(GraphQueryError::Timeout) => {
                    breaker.timeouts = breaker.timeouts.saturating_add(1);
                    if breaker.timeouts >= 3 {
                        breaker.disabled_until = Some(clock() + Duration::from_secs(60));
                    }
                }
            }
        }
        result.unwrap_or_default()
    }

    fn traverse(
        &self,
        request: &GraphSearch<'_>,
        seeds: &[&str],
        query: &mut impl FnMut(&str, Value) -> QueryResult,
    ) -> Result<(Vec<String>, BTreeMap<String, Value>), GraphQueryError> {
        let rows = query(
            NEIGHBORS,
            json!({
                "source_keys": seeds, "excluded_relationship_types": ["MENTIONED_IN", "RELATES_TO_CODE"],
            }),
        )?;
        let neighbors = self.neighbors(&rows, seeds, request.limit);
        let mut keys: Vec<_> = neighbors.iter().map(|edge| edge.key).collect();
        let clusters = if request.expand_clusters && self.tuning.cluster_per_entity > 0 {
            let sources: Vec<_> = seeds.iter().chain(&keys).copied().collect();
            let seen: HashSet<_> = sources.iter().copied().collect();
            let limit = sources
                .len()
                .saturating_mul(self.tuning.cluster_per_entity)
                .min(256);
            let rows = match query(
                CLUSTERS,
                json!({"source_keys": sources, "excluded_keys": sources, "limit": limit}),
            ) {
                Ok(rows) => rows,
                Err(GraphQueryError::Unavailable | GraphQueryError::Rejected) => Vec::new(),
                Err(error) => return Err(error),
            };
            rows.iter()
                .filter(|row| row["cluster_id"].as_i64().is_some_and(|id| id >= 0))
                .filter_map(|row| nonempty(row, "entity_key"))
                .filter(|key| !seen.contains(key))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let mut included: HashSet<_> = keys.iter().copied().collect();
        keys.extend(
            clusters
                .iter()
                .map(String::as_str)
                .filter(|key| included.insert(key)),
        );
        if keys.is_empty() {
            return Ok(Default::default());
        }
        let links = query(
            RELATED_LINKS,
            json!({"entity_keys": keys, "limit": request.limit}),
        )?;
        let ids: Vec<String> = links
            .iter()
            .filter_map(|row| nonempty(row, "memory_id").map(str::to_owned))
            .collect();
        let components = self.attribute(&ids, &neighbors, query)?;
        Ok((ids, components))
    }

    fn neighbors<'a>(&self, rows: &'a [Value], seeds: &[&str], limit: usize) -> Vec<Edge<'a>> {
        let mut selected = HashMap::<&str, Edge<'a>>::new();
        for seed in seeds {
            let mut source = HashMap::<&str, Edge<'a>>::new();
            for row in rows
                .iter()
                .filter(|row| nonempty(row, "source_key") == Some(*seed))
            {
                let Some(key) =
                    nonempty(row, "related_entity_key").filter(|key| !seeds.contains(key))
                else {
                    continue;
                };
                let decay = edge_decay(row, self.tuning.edge_half_life_days);
                let score = row["edge_weight"].as_f64().unwrap_or(1.0) * decay;
                select_strongest(
                    &mut source,
                    Edge {
                        key,
                        row,
                        score,
                        decay,
                    },
                );
            }
            for edge in strongest(source, 8) {
                select_strongest(&mut selected, edge);
            }
        }
        strongest(selected, limit.saturating_mul(4).max(8))
    }

    fn attribute(
        &self,
        ids: &[String],
        edges: &[Edge<'_>],
        query: &mut impl FnMut(&str, Value) -> QueryResult,
    ) -> Result<BTreeMap<String, Value>, GraphQueryError> {
        let edges: HashMap<_, _> = edges
            .iter()
            .filter(|edge| {
                edge.row["raw_weight"].is_number()
                    || edge.row["edge_support"].is_number()
                    || edge.decay != 1.0
            })
            .map(|edge| (edge.key, edge))
            .collect();
        if ids.is_empty() || edges.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut keys: Vec<_> = edges.keys().copied().collect();
        keys.sort_unstable();
        let rows = query(
            EDGE_ATTRIBUTION,
            json!({"entity_keys": keys, "memory_ids": ids}),
        )?;
        let mut best = BTreeMap::<String, &Edge<'_>>::new();
        for row in &rows {
            let (Some(id), Some(edge)) = (
                nonempty(row, "memory_id"),
                nonempty(row, "entity_key").and_then(|key| edges.get(key)),
            ) else {
                continue;
            };
            if !best
                .get(id)
                .is_some_and(|existing| existing.score >= edge.score)
            {
                best.insert(id.to_owned(), edge);
            }
        }
        Ok(best
            .into_iter()
            .map(|(id, edge)| {
                let blend = edge.row["raw_weight"].as_f64();
                let cap = self.tuning.cooccur_support_cap as f64;
                let support = edge.row["edge_support"]
                    .as_f64()
                    .filter(|_| cap > 0.0)
                    .map(|support| support.min(cap) / cap);
                let alpha = self.tuning.cooccur_alpha;
                let cosine = blend
                    .zip(support)
                    .filter(|_| alpha > 0.0)
                    .map(|(blend, support)| {
                        ((blend - (1.0 - alpha) * support) / alpha).clamp(0.0, 1.0)
                    });
                (
                    id,
                    json!({
                        "edge_cosine": cosine, "edge_support_norm": support,
                        "edge_weight_blend": blend, "edge_decay_factor": edge.decay,
                    }),
                )
            })
            .collect())
    }
}

struct Edge<'a> {
    key: &'a str,
    row: &'a Value,
    score: f64,
    decay: f64,
}

fn select_strongest<'a>(selected: &mut HashMap<&'a str, Edge<'a>>, candidate: Edge<'a>) {
    if !selected
        .get(candidate.key)
        .is_some_and(|edge| edge.score >= candidate.score)
    {
        selected.insert(candidate.key, candidate);
    }
}

fn strongest<'a>(source: HashMap<&str, Edge<'a>>, limit: usize) -> Vec<Edge<'a>> {
    let mut edges: Vec<_> = source.into_values().collect();
    edges.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.key.cmp(right.key))
    });
    edges.truncate(limit);
    edges
}

fn nonempty<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row[key].as_str().filter(|value| !value.is_empty())
}

pub(crate) fn decay_at(timestamp: DateTime<Utc>, now: DateTime<Utc>, half_life: f64) -> f64 {
    if half_life <= 0.0 {
        return 1.0;
    }
    let age = now
        .signed_duration_since(timestamp)
        .num_milliseconds()
        .max(0) as f64;
    0.5_f64.powf(age / (half_life * 86_400_000.0))
}

fn edge_decay(row: &Value, half_life: f64) -> f64 {
    let timestamp = row["updated_at"]
        .as_str()
        .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
        .map(|date| date.to_utc())
        .or_else(|| {
            row["updated_at"]
                .as_i64()
                .and_then(DateTime::from_timestamp_millis)
        });
    timestamp.map_or(1.0, |time| decay_at(time, Utc::now(), half_life))
}

/// Build an isolated maintenance fixture without claiming production routes.
#[doc(hidden)]
pub fn maintenance_fixture(context: &gobby_core::family::FamilyContext) -> axum::Router {
    maintenance::fixture_router(context)
}

/// Pair the dormant maintenance router with its queue runner for integration tests.
#[doc(hidden)]
pub fn maintenance_queue_fixture(
    context: &gobby_core::family::FamilyContext,
) -> Option<(axum::Router, GraphQueue)> {
    maintenance::fixture_with_queue(context)
}

/// Render a synthetic prompt record with the same loader as extraction.
#[doc(hidden)]
pub async fn render_prompt_fixture(
    context: &gobby_core::family::FamilyContext,
    path: &str,
    project: Option<uuid::Uuid>,
    variables: &serde_json::Map<String, Value>,
) -> Result<String, String> {
    let pool = context
        .serve_pool()
        .ok_or_else(|| "Memory storage unavailable".to_owned())?;
    let store = crate::store::MemoryStore::new(pool, context.clone());
    prompts::Prompt::load(&store, path, project)
        .await
        .and_then(|prompt| prompt.render(variables))
        .map_err(|error| error.to_string())
}

/// Invoke a maintenance tool before gateway registration.
#[doc(hidden)]
pub async fn maintenance_tool_fixture(
    context: &gobby_core::family::FamilyContext,
    tool: &str,
    arguments: &Value,
) -> Option<Value> {
    maintenance::fixture_tool(context, tool, arguments).await
}

/// Observe an admitted project reindex result without changing the global tool dispatch.
#[doc(hidden)]
pub async fn project_reindex_tool_fixture(
    context: &gobby_core::family::FamilyContext,
    project: uuid::Uuid,
) -> Option<serde_json::Value> {
    maintenance::fixture_project_reindex(context, project).await
}

/// Invoke a graph read tool against an isolated fixture context before gateway registration.
#[doc(hidden)]
pub async fn read_tool_fixture(
    context: &gobby_core::family::FamilyContext,
    project_id: &str,
    tool: &str,
    arguments: &Value,
) -> Option<Value> {
    let store = crate::store::MemoryStore::new(context.serve_pool()?, context.clone());
    match tool {
        "get_related_memories" => Some(
            crossrefs::related(
                &store,
                project_id,
                arguments["memory_id"].as_str()?,
                arguments["limit"].as_i64().unwrap_or(5),
                arguments["min_similarity"].as_f64().unwrap_or(0.0),
            )
            .await,
        ),
        "search_knowledge_graph" => Some(
            reads::search(
                &store,
                project_id,
                arguments["query"].as_str()?,
                arguments["limit"].as_i64().unwrap_or(10),
            )
            .await,
        ),
        _ => None,
    }
}
