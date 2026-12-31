mod results;
mod transport;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use gobby_core::{config::QdrantConfig, qdrant};
use serde_json::{Value, json};

use crate::{
    config::{GraphRead, SearchSettings, VectorRead},
    graph::{GraphSearchResult, cosine},
    store::{ListFilter, MemoryStore, MemoryType, Result, StoreError, Visibility},
};

pub(crate) use transport::{embed, remove_memory_node};
pub(crate) use transport::{open_graph, run_cypher};

const VECTOR_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct Search<'a> {
    pub query: &'a str,
    pub embed_text: Option<&'a str>,
    pub project_id: Option<&'a str>,
    pub include_global: bool,
    pub memory_type: Option<MemoryType>,
    pub limit: usize,
    pub min_score: f64,
    pub tags_all: &'a [String],
    pub tags_any: &'a [String],
    pub tags_none: &'a [String],
}

impl Search<'_> {
    fn embedding_query(&self) -> &str {
        self.embed_text
            .filter(|text| !text.is_empty())
            .unwrap_or(self.query)
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum CandidateVectorError {
    #[error("the memory vector collection is missing")]
    MissingCollection,
    #[error("the memory vector collection is unavailable")]
    Unavailable,
}

/// Fetch candidate vectors by ID without their payloads.
pub fn retrieve_candidate_vectors(
    config: &QdrantConfig,
    collection: &str,
    ids: &[String],
) -> std::result::Result<BTreeMap<String, Vec<f32>>, CandidateVectorError> {
    qdrant::retrieve_point_vectors(config, collection, ids, VECTOR_TIMEOUT).map_err(|error| {
        if matches!(error.downcast_ref::<qdrant::QdrantError>(),
            Some(qdrant::QdrantError::HttpStatus { status, .. }) if *status == qdrant::StatusCode::NOT_FOUND)
        {
            CandidateVectorError::MissingCollection
        } else {
            CandidateVectorError::Unavailable
        }
    })
}

pub(crate) async fn search(store: &MemoryStore, request: &Search<'_>) -> Result<Vec<Value>> {
    Ok(results::http_rows(
        search_with_metadata(store, request).await?,
    ))
}

pub(crate) async fn search_with_metadata(
    store: &MemoryStore,
    request: &Search<'_>,
) -> Result<Vec<Value>> {
    if request.limit == 0 {
        return Ok(Vec::new());
    }
    let mut settings = store.settings();
    let rows = search_candidates_with_settings(store, request, &mut settings).await?;
    if store
        .surface(&rows, settings.surface_debounce())
        .await
        .is_err()
    {
        tracing::warn!("Memory surfaced statistics transaction failed");
    }
    Ok(rows)
}

pub(crate) async fn search_candidates(
    store: &MemoryStore,
    request: &Search<'_>,
) -> Result<Vec<Value>> {
    search_candidates_with_settings(store, request, &mut store.settings()).await
}

async fn search_candidates_with_settings(
    store: &MemoryStore,
    request: &Search<'_>,
    settings: &mut SearchSettings,
) -> Result<Vec<Value>> {
    if request.limit == 0 {
        return Ok(Vec::new());
    }
    if !request.query.is_empty() && settings.embedding_dimension().is_none() {
        return Err(StoreError::InvalidEmbeddingDimension);
    }
    let rows = if request.query.is_empty() {
        let listed = store
            .list_with_tags(
                ListFilter {
                    project_id: request.project_id,
                    memory_type: request.memory_type,
                    limit: i64::try_from(request.limit).unwrap_or(i64::MAX),
                    offset: 0,
                    visibility: Visibility::Active,
                },
                request.tags_all,
                request.tags_any,
                request.tags_none,
            )
            .await?;
        listed["memories"].as_array().cloned().unwrap_or_default()
    } else if let Some(vector) = settings.vector(store.pool()).await
        && let Some(binding) = &vector.embedding
    {
        let config = binding.config.clone();
        let dim = binding.dim;
        let query = request.embedding_query().to_owned();
        let embedding = tokio::task::spawn_blocking(move || transport::embed(&config, &query, dim))
            .await
            .ok()
            .flatten()
            .ok_or(StoreError::Embedding)?;
        let graph = match settings.graph() {
            Some(graph) => match graph.resolve(store.family_context()).await {
                Ok(graph) => Some(graph),
                Err(_) => {
                    tracing::warn!("Memory graph search credential unavailable");
                    None
                }
            },
            None => None,
        };
        hybrid(
            store,
            request,
            Hybrid {
                vector: &vector,
                graph: graph.as_ref(),
                embedding: &embedding,
                rrf_k: settings.rrf_k(graph.is_some()),
                half_life: settings.memory_half_life(),
            },
        )
        .await?
    } else {
        keyword_only(store, request).await?
    };
    Ok(rows)
}

async fn keyword_only(store: &MemoryStore, request: &Search<'_>) -> Result<Vec<Value>> {
    let keyword = store
        .keyword(
            request.query,
            request.project_id,
            request.include_global,
            request.limit.saturating_mul(2),
        )
        .await?;
    let ids: Vec<_> = keyword.iter().map(|(id, _)| id.clone()).collect();
    let mut rows = active_records(store, request, &ids).await?;
    let records = keyword
        .into_iter()
        .filter_map(|(id, score)| {
            let mut row = rows.remove(&id)?;
            row["ranking_score"] = json!(score);
            row["search_via"] = json!("keyword");
            Some(row)
        })
        .take(request.limit)
        .collect();
    Ok(records)
}

async fn active_records(
    store: &MemoryStore,
    request: &Search<'_>,
    ids: &[String],
) -> Result<HashMap<String, Value>> {
    let rows = store
        .search_records(
            ids,
            request.project_id,
            request.include_global,
            request.memory_type,
        )
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            if !matches_tags(&row, request) {
                return None;
            }
            Some((row["id"].as_str()?.to_owned(), row))
        })
        .collect())
}

fn matches_tags(row: &Value, request: &Search<'_>) -> bool {
    let contains = |tag: &String| {
        row["tags"]
            .as_array()
            .is_some_and(|tags| tags.iter().any(|candidate| candidate.as_str() == Some(tag)))
    };
    request.tags_all.iter().all(contains)
        && (request.tags_any.is_empty() || request.tags_any.iter().any(contains))
        && !request.tags_none.iter().any(contains)
}

struct Hybrid<'a> {
    vector: &'a VectorRead,
    graph: Option<&'a GraphRead>,
    embedding: &'a [f32],
    rrf_k: f64,
    half_life: f64,
}

type Vectors = BTreeMap<String, Vec<f32>>;
type RankedLeg = Vec<(String, f64)>;

async fn hybrid(
    store: &MemoryStore,
    request: &Search<'_>,
    services: Hybrid<'_>,
) -> Result<Vec<Value>> {
    let mut width = request.limit.saturating_mul(2);
    let mut graph_memo = transport::GraphMemo::default();
    let mut vector_memo = Vectors::new();
    let mut score_memo = HashMap::new();
    let filter = transport::vector_filter(request);
    for round in 0..=3 {
        let keyword = store.keyword(
            request.query,
            request.project_id,
            request.include_global,
            width,
        );
        let graph = transport::graph(
            &store.graph_reader,
            services.graph,
            services.embedding,
            request,
            width,
            &mut graph_memo,
        );
        let semantic =
            transport::semantic(services.vector, services.embedding, width, filter.clone());
        let (keyword, graph, semantic) = tokio::join!(keyword, graph, semantic);
        let keyword = keyword.unwrap_or_else(|_| {
            tracing::warn!("Memory hybrid keyword search failed");
            Vec::new()
        });
        let semantic_ok = semantic.is_some();
        let semantic = semantic.unwrap_or_default();
        let exhausted =
            semantic.len() < width && graph.scored.len() < width && keyword.len() < width;
        let mut candidates = Candidates::new(semantic, graph, keyword, services.rrf_k);
        score_memo.extend(
            candidates
                .raw
                .iter()
                .map(|(id, score)| (id.clone(), *score)),
        );

        let missing: Vec<_> = candidates
            .ids
            .iter()
            .filter(|id| !vector_memo.contains_key(*id))
            .cloned()
            .collect();
        vector_memo.extend(transport::candidate_vectors(services.vector, missing).await);
        if semantic_ok {
            for id in &candidates.ids {
                if candidates.raw.contains_key(id) {
                    continue;
                }
                let score = score_memo.get(id).copied().or_else(|| {
                    vector_memo
                        .get(id)
                        .and_then(|vector| cosine(services.embedding, vector))
                });
                if let Some(score) = score {
                    score_memo.insert(id.clone(), score);
                    candidates.raw.insert(id.clone(), score);
                }
            }
        }
        let records = active_records(store, request, &candidates.ids).await?;
        let rows = results::materialize(
            records,
            &candidates,
            &vector_memo,
            request,
            services.half_life,
        );
        if rows.len() >= request.limit || exhausted || round == 3 {
            return Ok(rows);
        }
        width = width.saturating_mul(2);
    }
    Ok(Vec::new())
}

struct Candidates {
    ids: Vec<String>,
    raw: HashMap<String, f64>,
    fused: HashMap<String, f64>,
    semantic: HashSet<String>,
    graph: HashMap<String, f64>,
    keyword: HashSet<String>,
    rrf_applied: bool,
}

impl Candidates {
    fn new(semantic: RankedLeg, graph: GraphSearchResult, keyword: RankedLeg, k: f64) -> Self {
        let rrf_applied = [&semantic, &graph.scored, &keyword]
            .into_iter()
            .filter(|leg| !leg.is_empty())
            .count()
            > 1;
        let mut ids = Vec::new();
        let mut fused = HashMap::new();
        let semantic_only = !semantic.is_empty() && !rrf_applied;
        for leg in [&semantic, &graph.scored, &keyword] {
            for (rank, (id, score)) in leg.iter().enumerate() {
                let weight = if semantic_only {
                    *score
                } else {
                    1.0 / (k + rank as f64 + 1.0)
                };
                *fused.entry(id.clone()).or_insert_with(|| {
                    ids.push(id.clone());
                    0.0
                }) += weight;
            }
        }
        if rrf_applied {
            ids.sort_by(|left, right| fused[right].total_cmp(&fused[left]));
        }
        Self {
            ids,
            fused,
            semantic: semantic.iter().map(|(id, _)| id.clone()).collect(),
            raw: semantic.into_iter().collect(),
            graph: graph.scored.into_iter().collect(),
            keyword: keyword.into_iter().map(|(id, _)| id).collect(),
            rrf_applied,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::policy::embedding_text;

    #[test]
    fn embedding_text_override_keeps_keyword_query() {
        let query = "ordinary memory content";
        let why = embedding_text(query, Some("  an ordinary rationale  "));
        let mut request = Search {
            query,
            embed_text: None,
            project_id: None,
            include_global: true,
            memory_type: None,
            limit: 5,
            min_score: 0.0,
            tags_all: &[],
            tags_any: &[],
            tags_none: &[],
        };
        assert_eq!(request.embedding_query(), query);
        request.embed_text = Some("");
        assert_eq!(request.embedding_query(), query);
        request.embed_text = Some(&why);
        assert_eq!(
            request.embedding_query(),
            "ordinary memory content\n\nWhy: an ordinary rationale"
        );
        assert_eq!(request.query, query);
    }
}
