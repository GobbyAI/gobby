//! Scoped skill search, ported from Python's `search_skills` tool. The
//! embedding-preferred mode follows Python's keyword fallback chain until an
//! embedding backend is bound. Each call reads the current committed skill rows.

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

struct Candidate {
    id: Uuid,
    name: String,
    text: String,
    category: Option<String>,
    tags: Vec<String>,
    internal: bool,
}

impl Registry {
    pub async fn search_with_embedder(
        &self,
        project: Option<Uuid>,
        query: SearchQuery<'_>,
        _embedder: &impl Embedder,
    ) -> Result<Vec<SearchHit>, DomainError> {
        self.search(project, query).await
    }

    /// Python `search_skills`: enabled live skills in the caller's scope, one per name
    /// with the project row first, ranked within that visible set.
    pub async fn search(
        &self,
        project: Option<Uuid>,
        query: SearchQuery<'_>,
    ) -> Result<Vec<SearchHit>, DomainError> {
        if query.query.trim().is_empty() {
            return Err(DomainError::new(
                DomainErrorClass::Validation,
                "Query is required and cannot be empty",
            ));
        }
        let (wanted, window, filtered) = search_window(&query);
        let (rows, scores) = match query.mode {
            SearchMode::Keyword => {
                let rows = self
                    .pool()
                    .transaction(None, async |tx| -> Result<_, Failure> {
                        Ok(tx
                            .query(VISIBLE_CANDIDATES, &[&project, &INDEX_LIMIT])
                            .await?)
                    })
                    .await?;
                (rows, Ok(Vec::new()))
            }
            SearchMode::Embedding => {
                return Err(DomainError::new(
                    DomainErrorClass::Unavailable,
                    "Skill embeddings are unavailable",
                ));
            }
            SearchMode::EmbeddingPreferred | SearchMode::Hybrid { .. } => {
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
                    let scores =
                        search_async_in(&tx, &SKILLS, query.query, limit, &[], Some(&allowed))
                            .await;
                    if scores.is_ok() {
                        tx.commit().await.map_err(TransactionError::from)?;
                    }
                    // Dropping the transaction after a backend error rolls it back.
                    Ok::<_, Failure>((rows, scores))
                }
                .await?
            }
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
        let ranked = match scores {
            Ok(scores) => scores,
            Err(_) => fitted_scores(&candidates, query.query, window),
        };
        let scored = if ranked.is_empty() {
            rank_local(candidates, query.query)
        } else {
            let mut candidates: HashMap<Uuid, Candidate> = candidates
                .into_iter()
                .map(|candidate| (candidate.id, candidate))
                .collect();
            ranked
                .into_iter()
                .filter_map(|(id, score)| {
                    let id = Uuid::parse_str(&id).ok()?;
                    candidates.remove(&id).map(|candidate| (score, candidate))
                })
                .collect()
        };
        Ok(scored
            .into_iter()
            .take(window)
            .filter(|(_, candidate)| !filtered || admits(candidate, &query))
            .take(wanted)
            .filter(|(_, candidate)| query.include_internal || !candidate.internal)
            .take(query.top_k)
            .map(|(score, candidate)| SearchHit {
                skill_id: candidate.id,
                skill_name: candidate.name,
                score,
            })
            .collect())
    }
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
    // Python `Skill.is_internal`: a null top-level flag defers to `gobby.internal`.
    let internal = match metadata.get("internal") {
        Some(flag) if !flag.is_null() => truthy(flag),
        _ => truthy(&metadata["gobby"]["internal"]),
    };
    Candidate {
        id,
        text,
        name,
        category,
        tags,
        internal,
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
