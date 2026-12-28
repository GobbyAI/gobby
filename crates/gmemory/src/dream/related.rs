use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    time::{Duration, SystemTime},
};

use futures_util::future::BoxFuture;
use gobby_core::{
    config::QdrantConfig,
    qdrant::{self, SearchRequest},
    search::sanitize_pg_search_query,
};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::{
    DreamScope, DreamStore, DreamStoreError, DreamSweepConfig, DreamSweepError,
    orchestrator::{Candidate, SCOPE, iso_stamp},
};

/// Ranked stored-vector matches for one candidate.
pub struct DreamVectorHits {
    pub candidate: Uuid,
    pub matches: Vec<(Uuid, f64)>,
}

/// Search vectors for candidate IDs whose embeddings are already stored.
pub trait DreamVectors: Sync {
    fn search<'a>(
        &'a self,
        candidates: &'a [Uuid],
        scope: DreamScope,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<DreamVectorHits>, String>>;
}

/// Connects dream evidence to the selected persisted vector collection.
pub struct DreamStoredVectors {
    config: QdrantConfig,
    collection: String,
    timeout: Duration,
}

impl DreamStoredVectors {
    pub fn new(config: QdrantConfig, collection: String, timeout: Duration) -> Self {
        Self {
            config,
            collection,
            timeout,
        }
    }
}

impl DreamVectors for DreamStoredVectors {
    fn search<'a>(
        &'a self,
        candidates: &'a [Uuid],
        scope: DreamScope,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<DreamVectorHits>, String>> {
        let config = self.config.clone();
        let collection = self.collection.clone();
        let limit_time = self.timeout;
        let candidates: Vec<_> = candidates.iter().map(Uuid::to_string).collect();
        let filter = vector_filter(scope);
        Box::pin(async move {
            let started = std::time::Instant::now();
            tokio::task::spawn_blocking(move || {
                let remaining = || {
                    limit_time
                        .checked_sub(started.elapsed())
                        .filter(|time| !time.is_zero())
                        .ok_or_else(|| "stored-vector evidence timed out".to_owned())
                };
                let embeddings =
                    qdrant::retrieve_point_vectors(&config, &collection, &candidates, remaining()?)
                        .map_err(|_| "could not read stored candidate vectors".to_owned())?;
                embeddings
                    .into_iter()
                    .filter_map(|(id, vector)| {
                        Uuid::parse_str(&id)
                            .ok()
                            .map(|candidate| (candidate, vector))
                    })
                    .map(|(candidate, vector)| {
                        let request = SearchRequest {
                            vector,
                            limit,
                            filter: filter.clone(),
                        };
                        let matches = qdrant::search_scores_with_timeout(
                            &config,
                            &collection,
                            request,
                            remaining()?,
                        )
                        .map_err(|_| "stored-vector search failed".to_owned())?
                        .into_iter()
                        .filter_map(|(id, score)| Uuid::parse_str(&id).ok().map(|id| (id, score)))
                        .collect();
                        Ok(DreamVectorHits { candidate, matches })
                    })
                    .collect()
            })
            .await
            .map_err(|_| "stored-vector worker failed".to_owned())?
        })
    }
}

fn vector_filter(scope: DreamScope) -> Option<Value> {
    let global = |value| json!({"key": "is_global", "match": {"value": value}});
    let project = |id| json!({"key": "project_id", "match": {"value": id}});
    match scope {
        DreamScope::All => None,
        DreamScope::Global => Some(json!({"must": [global(true)]})),
        DreamScope::Project(id) => Some(json!({"must": [project(id), global(false)]})),
        DreamScope::ProjectAndGlobal(id) => Some(json!({"should": [project(id), global(true)]})),
    }
}

const VECTOR_MIN_SCORE: f64 = 0.35;
const FETCH_FALLBACK: usize = 20;
const TOP_K_FALLBACK: usize = 5;
type Hits = BTreeMap<Uuid, Vec<Uuid>>;

pub(super) async fn attach(
    store: &DreamStore,
    candidates: &mut [Candidate],
    scope: DreamScope,
    config: &DreamSweepConfig,
    vectors: Option<&dyn DreamVectors>,
) -> Result<(), DreamSweepError> {
    if scope == DreamScope::All {
        return Ok(());
    }
    let subjects: Vec<_> = candidates
        .iter()
        .map(|candidate| {
            (
                candidate.id,
                candidate.prompt["content"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    let evidence = timeout(
        config.evidence_phase_timeout,
        gather(store, &subjects, scope, config, vectors),
    )
    .await
    .map_err(|_| DreamSweepError::Evidence("phase timed out"))?
    .map_err(|failure| DreamSweepError::Evidence(failure.channel))?;
    for candidate in candidates {
        let related = evidence
            .ranked(candidate.id)
            .into_iter()
            .filter_map(|(id, matched)| {
                let record = evidence.records.get(&id)?;
                let delta = record.created.duration_since(candidate.created).ok()?;
                if delta.is_zero() {
                    return None;
                }
                Some(json!({
                    "id": id, "content": record.content, "memory_type": record.memory_type,
                    "created_at": iso_stamp(record.created), "matched_via": matched,
                    "newer_by_days": delta.as_secs_f64() / 86400.0,
                }))
            })
            .take(positive(config.evidence_top_k, TOP_K_FALLBACK))
            .collect::<Vec<Value>>();
        if !related.is_empty() {
            candidate.prompt["related_newer_memories"] = json!(related);
        }
    }
    Ok(())
}

/// Why related evidence for one memory could not be gathered, in the terms of Python's
/// `RelatedEvidenceChannelError` and `RelatedEvidencePhaseTimeoutError`.
#[derive(Debug, PartialEq)]
pub(crate) enum RelatedFailure {
    /// A required channel failed every attempt. Python's detail carries the exception text;
    /// this one never does: it names a timeout or a failed attempt.
    Channel {
        channel: &'static str,
        attempts: usize,
        detail: String,
    },
    /// The one work unit outran the evidence-phase budget.
    PhaseTimeout { seconds: f64 },
}

/// Port of `gather_related_evidence(..., temporal_direction="older", anchor_at=...)` for one
/// memory: the IDs of related memories in `scope` created before `anchor`, ranked, cut to
/// top-k. Unlike the sweep, the vector channel is required, as Python requires it.
pub(crate) async fn older(
    store: &DreamStore,
    subject: (Uuid, &str),
    anchor: SystemTime,
    scope: DreamScope,
    config: &DreamSweepConfig,
    vectors: Option<&dyn DreamVectors>,
) -> Result<Vec<Uuid>, RelatedFailure> {
    let Some(vectors) = vectors else {
        return Err(RelatedFailure::Channel {
            channel: "vector",
            attempts: 0,
            detail: "no vector store configured".into(),
        });
    };
    let evidence = timeout(
        config.evidence_phase_timeout,
        gather(store, &[subject], scope, config, Some(vectors)),
    )
    .await
    .map_err(|_| RelatedFailure::PhaseTimeout {
        seconds: config.evidence_phase_timeout.as_secs_f64(),
    })?
    .map_err(|failure| RelatedFailure::Channel {
        channel: failure.channel,
        attempts: failure.attempts,
        detail: if failure.timed_out {
            format!(
                "attempt exceeded {:.0}s",
                config.evidence_channel_timeout.as_secs_f64()
            )
        } else {
            "attempt failed".into()
        },
    })?;
    Ok(evidence
        .ranked(subject.0)
        .into_iter()
        .filter(|(id, _)| {
            evidence
                .records
                .get(id)
                .is_some_and(|record| record.created < anchor)
        })
        .map(|(id, _)| id)
        .take(positive(config.evidence_top_k, TOP_K_FALLBACK))
        .collect())
}

/// One channel's last failure after every attempt.
struct ChannelFailure {
    channel: &'static str,
    attempts: usize,
    timed_out: bool,
}

/// Keyword and vector hits per subject, and the visible rows they name.
struct Evidence {
    keyword: Hits,
    vector: Hits,
    records: BTreeMap<Uuid, RelatedRow>,
}

impl Evidence {
    /// The subject's related IDs in rank order, each with how it matched. Ranking never
    /// includes the subject itself.
    fn ranked(&self, subject: Uuid) -> Vec<(Uuid, &'static str)> {
        let lexical = self.keyword.get(&subject).map_or(&[][..], Vec::as_slice);
        let semantic = self.vector.get(&subject).map_or(&[][..], Vec::as_slice);
        rank(subject, lexical, semantic)
            .into_iter()
            .map(|id| {
                let matched = match (lexical.contains(&id), semantic.contains(&id)) {
                    (true, true) => "keyword+vector",
                    (true, false) => "keyword",
                    _ => "vector",
                };
                (id, matched)
            })
            .collect()
    }
}

/// Run the keyword and vector channels for each subject, then hydrate their hits in `scope`.
/// With no vectors, only the keyword channel runs.
async fn gather(
    store: &DreamStore,
    subjects: &[(Uuid, &str)],
    scope: DreamScope,
    config: &DreamSweepConfig,
    vectors: Option<&dyn DreamVectors>,
) -> Result<Evidence, ChannelFailure> {
    let ids: Vec<Uuid> = subjects.iter().map(|(id, _)| *id).collect();
    let limit = positive(config.evidence_fetch_limit, FETCH_FALLBACK);
    let queries: Vec<_> = subjects
        .iter()
        .map(|(id, content)| (*id, distinctive_terms(content)))
        .filter(|(_, query)| !query.is_empty())
        .collect();
    let keyword = retry(config, "keyword", || {
        keyword_with_fallback(
            store,
            &queries,
            scope,
            limit,
            config.evidence_channel_timeout,
        )
    });
    let vector = async {
        let Some(vectors) = vectors else {
            return Ok::<_, ChannelFailure>(Hits::new());
        };
        let results = retry(config, "vector", || vectors.search(&ids, scope, limit)).await?;
        Ok(results
            .into_iter()
            .map(|result| {
                let mut seen = BTreeSet::new();
                let hits = result
                    .matches
                    .into_iter()
                    .take(limit)
                    .filter(|(id, score)| {
                        score.is_finite() && *score >= VECTOR_MIN_SCORE && seen.insert(*id)
                    })
                    .map(|(id, _)| id)
                    .collect();
                (result.candidate, hits)
            })
            .collect::<Hits>())
    };
    let (keyword, vector) = tokio::try_join!(keyword, vector)?;
    let unique: Vec<_> = keyword
        .values()
        .chain(vector.values())
        .flatten()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let records = retry(config, "hydration", || hydrate(store, &unique, scope)).await?;
    Ok(Evidence {
        keyword,
        vector,
        records,
    })
}

fn positive(value: usize, fallback: usize) -> usize {
    if value == 0 { fallback } else { value }
}

async fn retry<T, E, F, Fut>(
    config: &DreamSweepConfig,
    channel: &'static str,
    mut operation: F,
) -> Result<T, ChannelFailure>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let attempts = positive(config.evidence_retry_attempts, 3);
    let mut timed_out = false;
    for attempt in 0..attempts {
        match timeout(config.evidence_channel_timeout, operation()).await {
            Ok(Ok(result)) => return Ok(result),
            Ok(Err(_)) => timed_out = false,
            Err(_) => timed_out = true,
        }
        if attempt < attempts - 1 {
            sleep(Duration::from_secs(if attempt == 0 { 1 } else { 4 })).await;
        }
    }
    Err(ChannelFailure {
        channel,
        attempts,
        timed_out,
    })
}

async fn keyword_with_fallback(
    store: &DreamStore,
    queries: &[(Uuid, String)],
    scope: DreamScope,
    limit: usize,
    deadline: Duration,
) -> Result<Hits, DreamStoreError> {
    match keyword(store, queries, scope, limit, deadline).await {
        Err(error) if parse_error(&error) => {
            let mut combined = Hits::new();
            for query in queries {
                match keyword(store, std::slice::from_ref(query), scope, limit, deadline).await {
                    Ok(result) => combined.extend(result),
                    Err(error) if parse_error(&error) => tracing::warn!(
                        "Dream evidence could not parse the keyword query for memory {}",
                        query.0
                    ),
                    Err(error) => return Err(error),
                }
            }
            Ok(combined)
        }
        outcome => outcome,
    }
}

/// The keyword query related evidence builds for one memory's content, and the ranked IDs it
/// finds in a scope. A test fixture: it lets a recording prove its keyword hits against
/// pg_search.
#[doc(hidden)]
pub async fn related_keyword_fixture(
    store: &DreamStore,
    content: &str,
    scope: DreamScope,
    limit: usize,
) -> Result<(String, Vec<Uuid>), DreamStoreError> {
    let query = distinctive_terms(content);
    if query.is_empty() {
        return Ok((query, Vec::new()));
    }
    let candidate = Uuid::nil();
    let mut hits = keyword_with_fallback(
        store,
        &[(candidate, query.clone())],
        scope,
        limit,
        DreamSweepConfig::default().evidence_channel_timeout,
    )
    .await?;
    Ok((query, hits.remove(&candidate).unwrap_or_default()))
}

fn parse_error(error: &DreamStoreError) -> bool {
    matches!(error, DreamStoreError::Database(error)
        if error.as_db_error().is_some_and(|error| error.message().to_ascii_lowercase().contains("could not parse query string")))
}

async fn keyword(
    store: &DreamStore,
    queries: &[(Uuid, String)],
    scope: DreamScope,
    limit: usize,
    deadline: Duration,
) -> Result<Hits, DreamStoreError> {
    if queries.is_empty() {
        return Ok(Hits::new());
    }
    let project = scope.project();
    let globals = scope.includes_global();
    let all = false;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut parameters: Vec<&(dyn ToSql + Sync)> = vec![&project, &globals, &all, &limit];
    let mut branches = Vec::with_capacity(queries.len());
    for (id, query) in queries {
        // Only placeholder numbers and the fixed visibility predicate enter the SQL text.
        let key = parameters.len() + 1;
        let argument = key + 1;
        parameters.extend([id as &(dyn ToSql + Sync), query as &(dyn ToSql + Sync)]);
        branches.push(format!(
            "SELECT ${key}::uuid AS candidate, ranked.id, row_number() OVER () AS rank
             FROM (SELECT m.id FROM memories m WHERE ({SCOPE}) AND m.deleted_at IS NULL
                 AND (m.content @@@ ${argument}::text OR m.tags_text @@@ ${argument}::text)
                 ORDER BY pdb.score(m.id) DESC, m.id ASC LIMIT $4) ranked"
        ));
    }
    let sql = branches.join(" UNION ALL ") + " ORDER BY candidate, rank";
    let mut connection = store.pool.get().await?;
    let transaction = connection.transaction().await?;
    transaction
        .batch_execute("SET LOCAL max_parallel_workers_per_gather = 0")
        .await?;
    let statement_timeout = format!("{}ms", deadline.as_millis().clamp(1, i32::MAX as u128));
    transaction
        .execute(
            "SELECT set_config('statement_timeout', $1, true)",
            &[&statement_timeout],
        )
        .await?;
    let rows = transaction.query(&sql, &parameters).await?;
    transaction.commit().await?;
    let mut hits = Hits::new();
    for row in rows {
        hits.entry(row.try_get(0)?)
            .or_default()
            .push(row.try_get(1)?);
    }
    Ok(hits)
}

struct RelatedRow {
    content: String,
    memory_type: String,
    created: SystemTime,
}

async fn hydrate(
    store: &DreamStore,
    ids: &[Uuid],
    scope: DreamScope,
) -> Result<BTreeMap<Uuid, RelatedRow>, DreamStoreError> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    // Backend hits establish rank only. Only the persisted, visible rows can reach a model.
    let sql = format!(
        "SELECT m.id, m.content, m.memory_type, m.created_at FROM memories m
        WHERE ({SCOPE}) AND m.deleted_at IS NULL AND m.id = ANY($4)"
    );
    let rows = store
        .pool
        .get()
        .await?
        .query(
            &sql,
            &[&scope.project(), &scope.includes_global(), &false, &ids],
        )
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok((
                row.try_get(0)?,
                RelatedRow {
                    content: row.try_get(1)?,
                    memory_type: row.try_get(2)?,
                    created: row.try_get(3)?,
                },
            ))
        })
        .collect()
}

fn rank(candidate: Uuid, lexical: &[Uuid], semantic: &[Uuid]) -> Vec<Uuid> {
    let mut scores = BTreeMap::<Uuid, f64>::new();
    for hits in [lexical, semantic] {
        for (offset, &id) in hits.iter().enumerate() {
            if id != candidate {
                *scores.entry(id).or_default() += 1.0 / (61.0 + offset as f64);
            }
        }
    }
    let mut ranked: Vec<_> = scores.into_iter().collect();
    ranked.sort_unstable_by(|(a, score_a), (b, score_b)| {
        score_b.total_cmp(score_a).then_with(|| a.cmp(b))
    });
    ranked.into_iter().map(|(id, _)| id).collect()
}

fn distinctive_terms(content: &str) -> String {
    const STOPWORDS: &[&str] = &[
        "about", "after", "again", "also", "among", "and", "are", "because", "before", "being",
        "between", "both", "can", "could", "does", "each", "for", "from", "had", "has", "have",
        "into", "its", "may", "more", "most", "must", "other", "our", "out", "over", "same",
        "should", "some", "such", "than", "that", "the", "their", "then", "there", "these", "they",
        "this", "through", "under", "uses", "was", "were", "when", "where", "which", "while",
        "with", "would", "your",
    ];
    let sanitized = sanitize_pg_search_query(content);
    let mut quoted = false;
    let terms = sanitized
        .split(|ch: char| {
            if ch == '"' {
                quoted = !quoted;
            }
            ch.is_whitespace() && !quoted
        })
        .filter(|token| {
            token.chars().count() >= 3 && !STOPWORDS.contains(&token.to_lowercase().as_str())
        });
    let (identifiers, remaining): (Vec<_>, Vec<_>) = terms.partition(|term| {
        let alpha = term.chars().any(char::is_alphabetic);
        term.contains('_')
            || (alpha && term.chars().any(char::is_numeric))
            || (term.chars().any(char::is_uppercase) && !term.chars().any(char::is_lowercase))
    });
    let task_refs: Vec<_> = content
        .match_indices('#')
        .filter_map(|(offset, _)| {
            let tail = &content[offset + 1..];
            let len = tail.bytes().take_while(u8::is_ascii_digit).count();
            (len >= 3).then(|| &tail[..len])
        })
        .collect();
    let mut seen = BTreeSet::new();
    task_refs
        .into_iter()
        .chain(identifiers)
        .chain(remaining)
        .filter(|term| seen.insert(*term))
        .take(24)
        .collect::<Vec<_>>()
        .join(" ")
}
