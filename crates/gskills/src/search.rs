//! Scoped skill search over committed rows, with optional caller-supplied embeddings.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::future::Future;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::TransactionError;
use gobby_core::search::keyword::{FittedIndex, TableSpec, search_async_in};
use serde_json::Value;
use uuid::Uuid;

use crate::registry::{Failure, Registry};

/// Python `search_skills` indexes `list_skills(..., limit=10_000)`.
const INDEX_LIMIT: i64 = 10_000;
const EMBEDDING_BATCH_SIZE: usize = 64;
const RRF_RANK_CONSTANT: f64 = 60.0;
const SKILLS: TableSpec = TableSpec {
    name: "skills",
    aliases: &[],
    columns: &["name", "description", "content"],
    tie_break: &["id"],
    active_column: None,
};
const VISIBLE_CANDIDATES: &str = "SELECT id, name, description, metadata::text FROM (
     SELECT DISTINCT ON (name) id, name, description, metadata FROM skills
      WHERE deleted_at IS NULL AND enabled
        AND (project_id IS NULL OR ($1::uuid IS NOT NULL AND project_id = $1::uuid))
      ORDER BY name, (project_id IS NOT NULL) DESC
 ) AS visible ORDER BY name LIMIT $2";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SearchMode {
    Keyword,
    EmbeddingPreferred,
    Embedding,
    Hybrid {
        keyword_weight: f64,
        embedding_weight: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingIntent {
    Document,
    Query,
}

/// A caller-supplied embedding service for already scoped search inputs.
pub trait Embedder {
    /// Return a finite vector of the same dimension for each input, in input order.
    fn embed(
        &self,
        texts: &[&str],
        intent: EmbeddingIntent,
    ) -> impl Future<Output = Result<Vec<Vec<f32>>, DomainError>> + Send;
}

#[derive(Debug)]
pub struct SearchQuery<'a> {
    pub query: &'a str,
    pub top_k: usize,
    pub mode: SearchMode,
    pub include_internal: bool,
    pub category: Option<&'a str>,
    pub tags_any: Option<&'a [&'a str]>,
    pub tags_all: Option<&'a [&'a str]>,
    pub allowed_names: Option<&'a [&'a str]>,
}

#[derive(Debug, PartialEq)]
pub struct SearchHit {
    pub skill_id: Uuid,
    pub skill_name: String,
    pub score: f64,
}

pub(crate) struct DiscoveryHit {
    pub(crate) hit: SearchHit,
    pub(crate) description: String,
    pub(crate) skillport: Value,
}

struct Candidate {
    id: Uuid,
    name: String,
    description: String,
    skillport: Value,
    text: String,
    category: Option<String>,
    tags: Vec<String>,
    internal: bool,
}

type RankedSkill = (Uuid, f64);
type Ranking = Vec<RankedSkill>;

impl Registry {
    /// Rank visible skills using the supplied embedder when the mode permits it.
    pub async fn search_with_embedder(
        &self,
        project: Option<Uuid>,
        query: SearchQuery<'_>,
        embedder: &impl Embedder,
    ) -> Result<Vec<SearchHit>, DomainError> {
        if query.mode == SearchMode::Keyword {
            return self.search(project, query).await;
        }
        validate_query(&query)?;
        let window = search_window(&query).1;
        if let SearchMode::Hybrid {
            keyword_weight,
            embedding_weight,
        } = query.mode
        {
            let backend_limit = window.saturating_mul(2);
            let (candidates, keyword) = self
                .search_candidates(project, Some((query.query, backend_limit)))
                .await?;
            let embedding =
                embedding_scores(embedder, &candidates, query.query, backend_limit).await;
            let ranked = (embedding.is_ok() || !keyword.is_empty()).then(|| {
                fuse_rankings([
                    (&keyword, keyword_weight),
                    (embedding.as_deref().unwrap_or_default(), embedding_weight),
                ])
            });
            return Ok(search_hits(candidates, ranked, &query));
        }

        let (candidates, _) = self.search_candidates(project, None).await?;
        match embedding_scores(embedder, &candidates, query.query, window).await {
            Ok(ranked) => Ok(search_hits(candidates, Some(ranked), &query)),
            Err(_) if query.mode == SearchMode::EmbeddingPreferred => {
                self.search(project, query).await
            }
            Err(error) => Err(error),
        }
    }

    /// Python `search_skills`: enabled live skills in the caller's scope, one per name
    /// with the project row first, ranked within that visible set.
    pub async fn search(
        &self,
        project: Option<Uuid>,
        query: SearchQuery<'_>,
    ) -> Result<Vec<SearchHit>, DomainError> {
        Ok(self
            .search_discovery(project, query)
            .await?
            .into_iter()
            .map(|result| result.hit)
            .collect())
    }

    pub(crate) async fn search_discovery(
        &self,
        project: Option<Uuid>,
        query: SearchQuery<'_>,
    ) -> Result<Vec<DiscoveryHit>, DomainError> {
        validate_query(&query)?;
        if query.mode == SearchMode::Embedding {
            return Err(DomainError::new(
                DomainErrorClass::Unavailable,
                "Skill embeddings are unavailable",
            ));
        }
        let window = search_window(&query).1;
        let keyword = match query.mode {
            SearchMode::Keyword | SearchMode::Embedding => None,
            SearchMode::EmbeddingPreferred => Some((query.query, window)),
            SearchMode::Hybrid { .. } => Some((query.query, window.saturating_mul(2))),
        };
        let (candidates, mut ranked) = self.search_candidates(project, keyword).await?;
        if let SearchMode::Hybrid { keyword_weight, .. } = query.mode {
            ranked = fuse_rankings([(&ranked, keyword_weight), (&[], 0.0)]);
        }
        let ranked = (!ranked.is_empty()).then_some(ranked);
        Ok(discovery_hits(candidates, ranked, &query))
    }

    async fn search_candidates(
        &self,
        project: Option<Uuid>,
        keyword: Option<(&str, usize)>,
    ) -> Result<(Vec<Candidate>, Ranking), DomainError> {
        let (rows, scores) = if let Some((query, window)) = keyword {
            async {
                let mut client = self.pool().get().await.map_err(TransactionError::from)?;
                let tx = client.transaction().await.map_err(TransactionError::from)?;
                tx.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                    .await
                    .map_err(TransactionError::from)?;
                let rows = tx
                    .query(VISIBLE_CANDIDATES, &[&project, &INDEX_LIMIT])
                    .await
                    .map_err(TransactionError::from)?;
                let ids: Vec<String> = rows
                    .iter()
                    .map(|row| row.get::<_, Uuid>(0).to_string())
                    .collect();
                let allowed: Vec<&str> = ids.iter().map(String::as_str).collect();
                let limit = i64::try_from(window).unwrap_or(i64::MAX);
                let scores = search_async_in(&tx, &SKILLS, query, limit, &[], Some(&allowed)).await;
                if scores.is_ok() {
                    tx.commit().await.map_err(TransactionError::from)?;
                }
                // Dropping the transaction after a backend error rolls it back.
                Ok::<_, Failure>((rows, scores))
            }
            .await?
        } else {
            let rows = self
                .pool()
                .transaction(None, async |tx| -> Result<_, Failure> {
                    Ok(tx
                        .query(VISIBLE_CANDIDATES, &[&project, &INDEX_LIMIT])
                        .await?)
                })
                .await?;
            (rows, Ok(Vec::new()))
        };
        let candidates = rows
            .into_iter()
            .map(|row| {
                let metadata = row
                    .get::<_, Option<String>>(3)
                    .map(|text| serde_json::from_str::<Value>(&text))
                    .transpose()
                    .map_err(DomainError::internal)?
                    .unwrap_or(Value::Null);
                Ok(candidate(
                    row.get(0),
                    row.get(1),
                    &row.get::<_, String>(2),
                    &metadata,
                ))
            })
            .collect::<Result<Vec<_>, DomainError>>()?;
        let scores = scores.unwrap_or_else(|_| {
            keyword.map_or_else(Vec::new, |(query, window)| {
                fitted_scores(&candidates, query, window)
            })
        });
        let ranked = scores
            .into_iter()
            .filter_map(|(id, score)| Some((Uuid::parse_str(&id).ok()?, score)))
            .collect();
        Ok((candidates, ranked))
    }
}

fn validate_query(query: &SearchQuery<'_>) -> Result<(), DomainError> {
    if query.query.trim().is_empty() {
        return Err(DomainError::new(
            DomainErrorClass::Validation,
            "Query is required and cannot be empty",
        ));
    }
    if let SearchMode::Hybrid {
        keyword_weight,
        embedding_weight,
    } = query.mode
        && [keyword_weight, embedding_weight]
            .iter()
            .any(|weight| !(0.0..=1.0).contains(weight))
    {
        return Err(DomainError::new(
            DomainErrorClass::Validation,
            "Search weights must be between 0 and 1",
        ));
    }
    Ok(())
}

fn search_hits(
    candidates: Vec<Candidate>,
    ranked: Option<Ranking>,
    query: &SearchQuery<'_>,
) -> Vec<SearchHit> {
    discovery_hits(candidates, ranked, query)
        .into_iter()
        .map(|result| result.hit)
        .collect()
}

fn discovery_hits(
    candidates: Vec<Candidate>,
    ranked: Option<Ranking>,
    query: &SearchQuery<'_>,
) -> Vec<DiscoveryHit> {
    let (wanted, window, filtered) = search_window(query);
    let scored = match ranked {
        None => rank_local(candidates, query.query),
        Some(ranked) => {
            let mut candidates: HashMap<Uuid, Candidate> = candidates
                .into_iter()
                .map(|candidate| (candidate.id, candidate))
                .collect();
            ranked
                .into_iter()
                .filter_map(|(id, score)| {
                    candidates.remove(&id).map(|candidate| (score, candidate))
                })
                .collect()
        }
    };
    scored
        .into_iter()
        .take(window)
        .filter(|(_, candidate)| !filtered || admits(candidate, query))
        .take(wanted)
        .filter(|(_, candidate)| query.include_internal || !candidate.internal)
        .take(query.top_k)
        .map(|(score, candidate)| DiscoveryHit {
            hit: SearchHit {
                skill_id: candidate.id,
                skill_name: candidate.name,
                score,
            },
            description: candidate.description,
            skillport: candidate.skillport,
        })
        .collect()
}

async fn embedding_scores(
    embedder: &impl Embedder,
    candidates: &[Candidate],
    query: &str,
    limit: usize,
) -> Result<Ranking, DomainError> {
    if candidates.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let query_vectors = embedder.embed(&[query], EmbeddingIntent::Query).await?;
    let [query_vector] = query_vectors.as_slice() else {
        return Err(invalid_embeddings());
    };
    if query_vector.is_empty() || query_vector.iter().any(|value| !value.is_finite()) {
        return Err(invalid_embeddings());
    }
    let query_magnitude = magnitude(query_vector);
    let mut ranked = Vec::new();
    for batch in candidates.chunks(EMBEDDING_BATCH_SIZE) {
        let texts: Vec<_> = batch
            .iter()
            .map(|candidate| candidate.text.as_str())
            .collect();
        let vectors = embedder.embed(&texts, EmbeddingIntent::Document).await?;
        if vectors.len() != batch.len() {
            return Err(invalid_embeddings());
        }
        for (candidate, vector) in batch.iter().zip(vectors) {
            if vector.len() != query_vector.len() || vector.iter().any(|value| !value.is_finite()) {
                return Err(invalid_embeddings());
            }
            let denominator = query_magnitude * magnitude(&vector);
            if denominator == 0.0 {
                continue;
            }
            let dot: f64 = query_vector
                .iter()
                .zip(vector)
                .map(|(&query_value, value)| f64::from(query_value) * f64::from(value))
                .sum();
            if dot > 0.0 {
                ranked.push((candidate.id, (dot / denominator).min(1.0)));
            }
        }
    }
    // Stable sort retains the candidate order for equal cosine scores.
    ranked.sort_by(|left, right| right.1.total_cmp(&left.1));
    ranked.truncate(limit);
    Ok(ranked)
}

fn invalid_embeddings() -> DomainError {
    DomainError::new(
        DomainErrorClass::Internal,
        "Embedding service returned invalid vectors",
    )
}

fn magnitude(vector: &[f32]) -> f64 {
    vector
        .iter()
        .map(|&value| f64::from(value).powi(2))
        .sum::<f64>()
        .sqrt()
}

fn fuse_rankings(rankings: [(&[RankedSkill], f64); 2]) -> Ranking {
    let active = rankings.iter().filter(|(ranking, _)| !ranking.is_empty());
    let total_weight: f64 = active.clone().map(|(_, weight)| weight).sum();
    let active_count = active.clone().count();
    let mut combined = HashMap::new();
    for (ranking, weight) in active {
        let weight = if total_weight > 0.0 {
            weight / total_weight
        } else {
            1.0 / active_count as f64
        };
        for (index, &(id, _)) in ranking.iter().enumerate() {
            let rank = index as f64 + 1.0;
            let score = (RRF_RANK_CONSTANT + 1.0) / (RRF_RANK_CONSTANT + rank);
            *combined.entry(id).or_insert(0.0) += weight * score;
        }
    }
    let mut ranked: Ranking = combined.into_iter().collect();
    ranked.sort_unstable_by(|left, right| right.1.total_cmp(&left.1).then(left.0.cmp(&right.0)));
    ranked
}

fn candidate(id: Uuid, name: String, description: &str, metadata: &Value) -> Candidate {
    let skillport = &metadata["skillport"];
    let tags: Vec<String> = skillport["tags"]
        .as_array()
        .map(|tags| {
            tags.iter()
                .filter_map(|tag| tag.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let category = metadata["category"]
        .as_str()
        .or_else(|| skillport["category"].as_str())
        .map(str::to_owned);
    let mut text = format!("{name} {description}");
    for part in tags.iter().chain(category.iter()) {
        text.push(' ');
        text.push_str(part);
    }
    Candidate {
        id,
        text,
        name,
        description: description.to_owned(),
        skillport: skillport.clone(),
        category,
        tags,
        internal: is_internal(metadata),
    }
}

pub(crate) fn is_internal(metadata: &Value) -> bool {
    // A null top-level flag defers to the nested flag.
    match metadata.get("internal") {
        Some(flag) if !flag.is_null() => truthy(flag),
        _ => truthy(&metadata["gobby"]["internal"]),
    }
}

/// Rank local keyword matches with Python's lexical tie break.
fn rank_local(candidates: Vec<Candidate>, query: &str) -> Vec<(f64, Candidate)> {
    let lowered = query.to_lowercase();
    let terms: Vec<String> = lowered
        .replace('-', " ")
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let mut scored: Vec<(f64, Candidate)> = candidates
        .into_iter()
        .filter_map(|candidate| {
            let score = score(&candidate, &terms, &lowered)?;
            Some((score, candidate))
        })
        .collect();
    scored.sort_by(|(left, a), (right, b)| {
        right
            .partial_cmp(left)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.name.cmp(&b.name))
    });
    scored
}

fn fitted_scores(candidates: &[Candidate], query: &str, limit: usize) -> Vec<(String, f64)> {
    let items: Vec<_> = candidates
        .iter()
        .map(|candidate| (candidate.id.to_string(), candidate.text.as_str()))
        .collect();
    let items: Vec<_> = items
        .iter()
        .map(|(id, text)| (id.as_str(), *text))
        .collect();
    let mut index = FittedIndex::default();
    index.fit(&items);
    index.search(query, limit)
}

/// Over-fetch first for internal skills and again for category, tag and name filters.
fn search_window(query: &SearchQuery<'_>) -> (usize, usize, bool) {
    let wanted = if query.include_internal {
        query.top_k
    } else {
        query.top_k.saturating_mul(3)
    };
    // Python builds filters only for a truthy category or tag list, or present names.
    let filtered = query.category.is_some_and(|category| !category.is_empty())
        || query.tags_any.is_some_and(|tags| !tags.is_empty())
        || query.tags_all.is_some_and(|tags| !tags.is_empty())
        || query.allowed_names.is_some();
    let window = if filtered {
        wanted.saturating_mul(3)
    } else {
        wanted
    };
    (wanted, window, filtered)
}

/// Python's local scorer: term coverage, name coverage, and the whole query.
fn score(candidate: &Candidate, terms: &[String], lowered: &str) -> Option<f64> {
    let text = candidate.text.to_lowercase();
    let matched = terms
        .iter()
        .filter(|term| text.contains(term.as_str()))
        .count();
    if terms.is_empty() || matched == 0 {
        return None;
    }
    let name = candidate.name.to_lowercase();
    let named = terms
        .iter()
        .filter(|term| name.contains(term.as_str()))
        .count();
    let total = terms.len() as f64;
    let whole = if text.contains(lowered) { 0.1 } else { 0.0 };
    Some((0.75 * (matched as f64 / total) + 0.15 * (named as f64 / total) + whole).min(1.0))
}

fn admits(candidate: &Candidate, query: &SearchQuery<'_>) -> bool {
    let has = |tag: &&str| candidate.tags.iter().any(|own| own == tag);
    query
        .category
        .is_none_or(|category| candidate.category.as_deref() == Some(category))
        && query.tags_any.is_none_or(|tags| tags.iter().any(has))
        && query.tags_all.is_none_or(|tags| tags.iter().all(has))
        && query
            .allowed_names
            .is_none_or(|names| names.contains(&candidate.name.as_str()))
}

/// Python truthiness for a metadata flag.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}
